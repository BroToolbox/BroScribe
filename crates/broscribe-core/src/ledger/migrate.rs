//! Ledgers for what existed before ledgers (design.md, "Deletion and
//! cleanup invariants", migration). Conservative: an item is listed only
//! when BroScribe's own records name this meeting by its ID with matching
//! identity evidence. Anything ambiguous stays unlisted, so it is never
//! deleted.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::{
    Entry, Kind, Ledger, Mark, Owner, Store, Stores, capture_mark, file_mark, owner_of_job,
};
use crate::cleanup;
use crate::error::{Error, Result};
use crate::library::{Library, WriteTx};
use crate::queue::{Job, MANIFEST_KIND, Queue, is_import_kind};
use crate::schema::{Meeting, Source};

/// A store's marker: its migration ran.
const MIGRATED: &str = ".migrated";

fn migrated(store: &Store) -> bool {
    // inspected: an absent or unreadable marker runs the (idempotent)
    // migration again
    store.dir.join(MIGRATED).is_file()
}

fn mark_migrated(store: &Store) -> Result<()> {
    crate::fsutil::create_dir_durable(&store.dir)?;
    crate::fsutil::write_atomic(&store.dir.join(MIGRATED), b"1\n")
}

/// A pending ledger repair does not turn a current owner into a legacy one.
/// Only checks this store's own ledger file for the target owner.
pub(super) fn needs_original_ledger(
    store: &Store,
    own: &Path,
    item: &cleanup::PendingItem,
) -> bool {
    if item.path != own
        || !matches!(
            item.reason,
            cleanup::Doubt::Unreadable | cleanup::Doubt::Damaged | cleanup::Doubt::RestoreLedger
        )
    {
        return false;
    }
    let Some(owner) = own
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(Owner::parse)
    else {
        return false;
    };
    match store.read(&owner) {
        Ok(Some(ledger))
            if store.kind == super::StoreKind::Library && matches!(owner, Owner::Meeting(_)) =>
        {
            // A job writer can recreate this meeting's ledger. Without its
            // folder entry there is still no ownership evidence to restore.
            ledger.meeting_folders().next().is_none()
        }
        Ok(Some(_)) => false,
        Ok(None) | Err(_) => true,
    }
}

/// What the library's meetings say, read once for a migration.
struct Survey {
    meetings: Vec<(PathBuf, Meeting)>,
    jobs: Vec<Job>,
    people: crate::render::PeopleLookup,
    recording_sha_counts: HashMap<String, usize>,
    source_id_counts: HashMap<String, usize>,
}

impl Survey {
    fn read(lib: &Library) -> Result<Self> {
        let mut meetings = Vec::new();
        let mut recording_sha_counts: HashMap<String, usize> = HashMap::new();
        let mut source_id_counts: HashMap<String, usize> = HashMap::new();
        for dir in lib.list_meeting_dirs()? {
            // A record that does not read gets no ledger: nothing of it is
            // ever deleted until it reads again.
            let Ok(meeting) = lib.load_meeting_without_words_at(&dir) else {
                continue;
            };
            if let Some(recording) = &meeting.recording {
                *recording_sha_counts
                    .entry(recording.sha256.clone())
                    .or_insert(0) += 1;
            }
            if let Some(source_id) = &meeting.source_id {
                *source_id_counts.entry(source_id.clone()).or_insert(0) += 1;
            }
            meetings.push((dir, meeting));
        }
        let jobs = match Queue::open_existing(lib.root())? {
            Some(queue) => queue.jobs()?,
            None => Vec::new(),
        };
        let people = lib.people_lookup().unwrap_or_default();
        Ok(Self {
            meetings,
            jobs,
            people,
            recording_sha_counts,
            source_id_counts,
        })
    }
}

fn has_path_only_template(store: &Store, dir: &Path, ledger: &Ledger) -> bool {
    let templates = dir.join(crate::paths::MEETING_TEMPLATES_DIR);
    ledger.entries.iter().any(|entry| {
        entry.kind == Kind::Record
            && entry.mark == Mark::Rewritten
            && !super::is_legacy_entry(ledger, entry)
            && store.resolve(entry).parent() == Some(&templates)
    })
}

fn upgrade_template_marks(
    store: &Store,
    dir: &Path,
    meeting: &Meeting,
    ledger: &mut Ledger,
    people: &crate::render::PeopleLookup,
) -> bool {
    if !has_path_only_template(store, dir, ledger) {
        return false;
    }
    let Ok(Some(bound)) = cleanup::StoreRoot::open(store.base()) else {
        return false;
    };
    let templates = dir.join(crate::paths::MEETING_TEMPLATES_DIR);
    let mut changed = false;
    for entry in &mut ledger.entries {
        if entry.kind != Kind::Record || entry.mark != Mark::Rewritten || entry.legacy == Some(true)
        {
            continue;
        }
        let path = store.resolve(entry);
        if path.parent() != Some(&templates) {
            continue;
        }
        let Some(template_id) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".md"))
        else {
            continue;
        };
        if let Some(mark) = super::prove_template_file(&bound, &path, meeting, template_id, people)
        {
            entry.mark = mark;
            changed = true;
        }
    }
    changed
}

/// Runs the library store's migration once: a ledger for every readable
/// meeting that has none, and each proven recording session's link to its
/// meeting. Runs in the first write of a process (`tx` holds the lock).
pub fn migrate_library(tx: &WriteTx<'_>) -> Result<()> {
    let lib = tx.library();
    let store = Store::library(lib.root());
    if migrated(&store) {
        return Ok(());
    }
    let survey = Survey::read(lib)?;
    let queue = Queue::open_existing(lib.root())?;
    let pending = cleanup::pending_entries(lib.root())?;
    for (dir, meeting) in &survey.meetings {
        // The ledger is the meeting's: it never lists a copy's files.
        if !crate::library::is_meeting_home(dir, &meeting.id) {
            continue;
        }
        let owner = Owner::Meeting(meeting.id.clone());
        let file = store.file(&owner);
        if store.awaiting_repair(&file)
            || pending
                .iter()
                .flat_map(|entry| &entry.items)
                .any(|item| item.path == file && needs_original_ledger(&store, &file, item))
        {
            continue;
        }
        let existing = match store.read(&owner)? {
            Some(mut current) if !current.only_jobs() => {
                let mut changed = store
                    .rebase_meeting(&mut current, dir)
                    .is_ok_and(|changed| changed);
                changed |=
                    upgrade_template_marks(&store, dir, meeting, &mut current, &survey.people);
                if changed {
                    store.write(&current)?;
                }
                continue;
            }
            existing => existing,
        };
        let (ledger, session) = build(lib, queue.as_ref(), &survey, dir, meeting, existing);
        store.write(&ledger)?;
        if let Some(session) = session {
            store.adopt(&session, &meeting.id)?;
        }
    }
    mark_migrated(&store)
}

/// Resolves moved paths in a current ledger or completes a legacy ledger in memory.
pub fn migrated_ledger(lib: &Library, dir: &Path, meeting: &Meeting) -> Result<Option<Ledger>> {
    let mut survey = None;
    migrated_ledger_with_survey(lib, dir, meeting, &mut survey)
}

/// Same as [`migrated_ledger`], reusing one [`Survey`] across a batch review.
fn migrated_ledger_with_survey(
    lib: &Library,
    dir: &Path,
    meeting: &Meeting,
    cached_survey: &mut Option<Survey>,
) -> Result<Option<Ledger>> {
    let store = Store::library(lib.root());
    let owner = Owner::Meeting(meeting.id.clone());
    let file = store.file(&owner);
    if store.awaiting_repair(&file) {
        return Ok(None);
    }
    let existing = match store.read(&owner) {
        Ok(Some(mut ledger)) if !ledger.only_jobs() => {
            let mut changed = store.rebase_meeting(&mut ledger, dir)?;
            if has_path_only_template(&store, dir, &ledger) {
                let people = match cached_survey.as_ref() {
                    Some(survey) => survey.people.clone(),
                    None => lib.people_lookup().unwrap_or_default(),
                };
                changed |= upgrade_template_marks(&store, dir, meeting, &mut ledger, &people);
            }
            return Ok(changed.then_some(ledger));
        }
        Ok(existing) => existing,
        // `plan_owner` reads the same ledger and records its repair doubt.
        Err(_) => return Ok(None),
    };
    if cleanup::pending_entries(lib.root())?
        .iter()
        .flat_map(|entry| &entry.items)
        .any(|item| item.path == file && needs_original_ledger(&store, &file, item))
    {
        return Ok(None);
    }
    let survey = match cached_survey {
        Some(survey) => survey,
        None => cached_survey.insert(Survey::read(lib)?),
    };
    let queue = Queue::open_existing(lib.root())?;
    Ok(Some(
        build(lib, queue.as_ref(), survey, dir, meeting, existing).0,
    ))
}

/// `meeting`'s conservative ledger, with the recording session a record
/// job proved its own.
fn build(
    lib: &Library,
    queue: Option<&Queue>,
    survey: &Survey,
    dir: &Path,
    meeting: &Meeting,
    existing: Option<Ledger>,
) -> (Ledger, Option<String>) {
    let root = lib.root();
    let mut ledger = existing.unwrap_or_else(|| Ledger::new(Owner::Meeting(meeting.id.clone())));
    ledger.migrated = true;
    let mut put = |path: PathBuf, kind: Kind, mark: Mark, legacy: bool| {
        if let Ok(rel) = path.strip_prefix(root)
            && !ledger.entries.iter().any(|entry| entry.path == rel)
        {
            let entry = if legacy {
                Entry::legacy(rel.to_owned(), kind, mark)
            } else {
                Entry::new(rel.to_owned(), kind, mark)
            };
            ledger.put(entry);
        }
    };
    put(dir.to_owned(), Kind::Folder, Mark::Folder, false);
    for name in [crate::paths::MEETING_JSON, crate::paths::MEETING_MD] {
        put(dir.join(name), Kind::Record, Mark::Rewritten, false);
    }
    if !meeting.template_results.is_empty() {
        let templates = dir.join(crate::paths::MEETING_TEMPLATES_DIR);
        put(templates.clone(), Kind::Folder, Mark::Folder, false);
        for result in &meeting.template_results {
            if crate::templates::validate_id(&result.template_id).is_ok() {
                put(
                    templates.join(format!("{}.md", result.template_id)),
                    Kind::Record,
                    Mark::Rewritten,
                    false,
                );
            }
        }
    }
    // Sidecars (`roster.json`, `captions.jsonl`) have no recorded creation mark
    // without the original ledger, so they stay unlisted and are never deleted.
    if let Some(file) = crate::lifecycle::owned_recording_file(dir, meeting) {
        // Legacy audio created by an older version stays frozen.
        // inspected: a file that is not there or not ordinary is not listed
        if let Ok(mark) = file_mark(&file) {
            let file = match file.strip_prefix(root) {
                Ok(_) => Some(file),
                Err(_) => match (root.canonicalize(), file.canonicalize()) {
                    (Ok(r), Ok(f)) => f.strip_prefix(&r).ok().map(|rel| root.join(rel)),
                    _ => None,
                },
            };
            if let Some(file) = file {
                put(file, Kind::Recording, mark, true);
            }
        }
    }
    let session = match queue {
        Some(queue) => adopt_jobs(queue, survey, meeting, &mut |path, kind, mark| {
            put(path, kind, mark, true)
        }),
        None => None,
    };
    if !meeting.template_results.is_empty() {
        upgrade_template_marks(
            &Store::library(root),
            dir,
            meeting,
            &mut ledger,
            &survey.people,
        );
    }
    (ledger, session)
}

/// The job folders whose records name `meeting` by its ID: jobs keyed by
/// its ID, the record jobs of its session that recorded its ID, their
/// siblings with the same capture journal, and the import of its file when
/// no other meeting has that file.
fn adopt_jobs(
    queue: &Queue,
    survey: &Survey,
    meeting: &Meeting,
    put: &mut impl FnMut(PathBuf, Kind, Mark),
) -> Option<String> {
    let id = meeting.id.as_str();
    let mut job = |j: &Job| {
        put(
            queue.job_dir(&j.id),
            Kind::Job,
            super::job_mark(j.id.as_str(), &j.input),
        )
    };
    for j in &survey.jobs {
        match j.kind.as_str() {
            kind if is_import_kind(kind)
                && meeting
                    .recording
                    .as_ref()
                    .is_some_and(|r| r.sha256 == j.key)
                && survey.recording_sha_counts.get(&j.key).copied() == Some(1) =>
            {
                job(j)
            }
            MANIFEST_KIND
                if meeting.source == Source::Import
                    && meeting.source_id.as_deref() == Some(j.key.as_str())
                    && survey.source_id_counts.get(&j.key).copied() == Some(1) =>
            {
                job(j)
            }
            _ if owner_of_job(&j.kind, &j.key) == Some(Owner::Meeting(meeting.id.clone())) => {
                job(j)
            }
            _ => {}
        }
    }
    // The recording's session: a record job that recorded this meeting's ID.
    let session = meeting
        .source_id
        .as_deref()
        .and_then(|s| s.strip_prefix("recording:"))
        .filter(|s| crate::lifecycle::is_session_id(s))?;
    let records: Vec<&Job> = survey
        .jobs
        .iter()
        .filter(|j| owner_of_job(&j.kind, &j.key) == Some(Owner::Session(session.to_owned())))
        .collect();
    let proven: Vec<&Job> = records
        .iter()
        .copied()
        .filter(|j| {
            matches!(queue.recorded_meeting_id(&j.id), Ok(Some(m)) if m.as_str() == id)
                && j.recording_journal(session).is_some()
        })
        .collect();
    if proven.is_empty() {
        return None;
    }
    for j in &records {
        let sibling = j.recording_journal(session).is_some_and(|dir| {
            proven
                .iter()
                .any(|p| p.matches_recording_journal(session, dir))
        });
        let recorded = queue.recorded_meeting_id(&j.id);
        let consistent =
            matches!(&recorded, Ok(None)) || matches!(&recorded, Ok(Some(m)) if m.as_str() == id);
        if sibling && consistent {
            job(j);
        }
    }
    Some(session.to_owned())
}

/// Lists this profile's older capture journals for the open library once.
pub fn migrate_profile(lib: &Library, stores: &Stores) -> Result<()> {
    let canonical = lib
        .root()
        .canonicalize()
        .map_err(|e| Error::io_at(lib.root(), e))?;
    // A folder that is not there holds nothing from before ledgers; a
    // read-only command never creates it.
    let unborn = |store: &Store| matches!(cleanup::present(store.base()), Ok(false));
    if let Some(store) = &stores.journal
        && !migrated(store)
        && !unborn(store)
    {
        for dir in cleanup::entries(store.base())? {
            let dir = dir.path();
            let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !crate::lifecycle::is_session_id(name) {
                continue;
            }
            // inspected: a journal that does not read as its session's is
            // never listed
            let Ok(mark) = capture_mark(&dir) else {
                continue;
            };
            let Mark::Capture {
                session,
                started_at,
                library: Some(library),
            } = &mark
            else {
                continue;
            };
            if session != name
                || cleanup::path_identity(library) != canonical
                || !crate::lifecycle::discard_allows_migration(
                    lib.root(),
                    store.base(),
                    session,
                    &mark,
                )?
            {
                continue;
            }
            let session_owner = Owner::Session(session.clone());
            let library = &stores.library;
            if library.awaiting_repair(&library.file(&session_owner))
                || store.awaiting_repair(&store.file(&session_owner))
                || store.read(&session_owner).is_err()
            {
                return Ok(());
            }
            let Ok(pointer) = library.read(&session_owner) else {
                return Ok(());
            };
            let pointer = pointer.and_then(|ledger| ledger.meeting);
            let owner = match pointer {
                Some(meeting)
                    if lib.load_meeting(&meeting).is_ok_and(|m| {
                        chrono::DateTime::parse_from_rfc3339(started_at)
                            .is_ok_and(|t| t == m.started_at)
                    }) =>
                {
                    Owner::Meeting(meeting)
                }
                _ => Owner::Session(session.clone()),
            };
            if library.awaiting_repair(&library.file(&owner))
                || library.read(&owner).is_err()
                || store.awaiting_repair(&store.file(&owner))
                || store.read(&owner).is_err()
            {
                return Ok(());
            }
            put_migrated(store, &owner, &dir, Kind::Journal, mark)?;
        }
        mark_migrated(store)?;
    }
    // A playback job is no proof that an old cache is exclusively owned.
    // Its bytes may still be the original of a reference in a closed library.
    Ok(())
}

/// Lists `path` for `owner` as the migration found it. Never alters an entry
/// that this version already recorded.
fn put_migrated(store: &Store, owner: &Owner, path: &Path, kind: Kind, mark: Mark) -> Result<()> {
    let path = store.relative(path)?;
    if let Some(existing) = store.read(owner)?
        && existing.entries.iter().any(|entry| entry.path == path)
    {
        return Ok(());
    }
    store.update(owner, |ledger| {
        if !ledger.entries.iter().any(|entry| entry.path == path) {
            if ledger.entries.is_empty() {
                ledger.migrated = true;
            }
            // A journal entry is valid only for one of its ledger's sessions.
            if let (Owner::Meeting(_), Mark::Capture { session, .. }) = (owner, &mark)
                && !ledger.sessions.contains(session)
            {
                ledger.sessions.push(session.clone());
            }
            // Legacy capture journals created by an older version stay frozen.
            ledger.entries.push(Entry::legacy(path, kind, mark));
        }
    })
}
