use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use broscribe_core::calendar::AccountId;
use broscribe_core::cleanup::{self, Removal, Target};
use broscribe_core::index::Index;
use broscribe_core::ops::{self, ForgetOutcome, ForgetPreview};
use broscribe_core::retention::PLAYBACK_CACHE_DIR;
use broscribe_core::{Error, Library, PersonId, Result, WriteTx, lifecycle};
use broscribe_platform::profile_cleanup::canonical_generation;

use crate::IntegrationId;
use crate::store::{FileLock, INTEGRATIONS_DIR, PHOTOS_DIR, STATE_LOCK, account_dir};

pub enum ForgetSubject<'a> {
    Reference(&'a str),
    /// The caller verifies this pending ID under the library writer lock.
    Pending(&'a PersonId),
}

pub fn preview_forget(
    lib: &Library,
    data_dir: &Path,
    person: &str,
    voice_only: bool,
) -> Result<ForgetPreview> {
    ops::preview_forget(lib, person, !voice_only, |id, plan| {
        plan_photos(data_dir, id, plan);
    })
}

/// The committed result shared by CLI, MCP and daemon writers.
pub fn forget_result(outcome: &ForgetOutcome, voice_only: bool) -> Result<serde_json::Value> {
    use serde_json::json;

    let mut value =
        serde_json::to_value(outcome).map_err(|error| Error::Internal(error.to_string()))?;
    if outcome.is_pending() {
        value["state"] = json!("pending");
    }
    if !voice_only {
        // Photo files were removed before the hint and record updates.
        value["photos"] = json!({ "status": "complete" });
    }
    Ok(value)
}

/// Run a forget and collect any follow-up inputs under the same library write.
/// Photo publication and generation-checked library writes use the integration
/// locks first, so take them in that order and keep them through the removal.
pub fn with_forget<T>(
    lib: &Library,
    data_dir: &Path,
    subject: ForgetSubject<'_>,
    voice_only: bool,
    check: impl FnOnce() -> Result<()>,
    collect: impl FnOnce(&mut WriteTx<'_>, &mut Index, ForgetOutcome) -> Result<T>,
) -> Result<T> {
    let locks = (!voice_only).then(|| lock_photo_stores(data_dir));
    ops::with_index_checked(
        &lib.clone().with_cleanup_profile(data_dir),
        check,
        |tx, index| {
            let photos = |id: &PersonId, plan: &mut Removal| match &locks {
                Some(Ok(_)) => plan_photos(data_dir, id, plan),
                Some(Err(error)) => plan.failed(error, &data_dir.join(INTEGRATIONS_DIR)),
                None => {}
            };
            let outcome = match subject {
                ForgetSubject::Reference(person) if voice_only => {
                    ops::forget_voice(tx, index, person)
                }
                ForgetSubject::Reference(person) => {
                    ops::forget_person_with(tx, index, person, photos)
                }
                ForgetSubject::Pending(id) => ops::retry_forget(tx, index, id, !voice_only, photos),
            }?;
            collect(tx, index, outcome)
        },
    )
}

fn lock_photo_stores(data_dir: &Path) -> Result<Vec<FileLock>> {
    photo_dir(&data_dir.join(INTEGRATIONS_DIR))?;
    let mut locks = Vec::new();
    for id in IntegrationId::ALL {
        let dir = account_dir(data_dir, id);
        photo_dir(&dir)?;
        for name in [STATE_LOCK, "accounts.lock"] {
            let path = dir.join(name);
            let lock =
                FileLock::acquire(&path, Duration::from_secs(70)).map_err(|error| match error {
                    crate::IntegrationError::Core(error @ Error::Io { .. }) => error,
                    error => Error::io_at(&path, std::io::Error::other(error.code())),
                })?;
            locks.push(lock);
        }
    }
    Ok(locks)
}

fn plan_photos(data_dir: &Path, id: &PersonId, plan: &mut Removal) {
    let dirs = photo_dirs(
        data_dir,
        |_, _| true,
        |error, path| plan.failed(error, path),
    );
    let name = format!("{id}.img");
    for dir in dirs {
        // A directory in the flat photo's slot is a doubt, not a generation.
        if dir.file_name().is_some_and(|entry| entry != name.as_str()) {
            plan.file(&dir.join(&name));
        }
    }
}

fn photo_dirs(
    data_dir: &Path,
    include_account: impl Fn(IntegrationId, &Path) -> bool,
    mut failed: impl FnMut(&Error, &Path),
) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let root = data_dir.join(INTEGRATIONS_DIR);
    if !inspect_dir(&root, &mut failed) {
        return dirs;
    }
    for provider in IntegrationId::ALL {
        let dir = account_dir(data_dir, provider);
        if !inspect_dir(&dir, &mut failed) {
            continue;
        }
        let accounts = photo_subdirs(&dir.join("accounts"), &mut failed)
            .into_iter()
            .filter(|path| include_account(provider, path));
        for account in std::iter::once(dir).chain(accounts) {
            let photos = account.join(PHOTOS_DIR);
            if inspect_dir(&photos, &mut failed) {
                dirs.extend(photo_subdirs(&photos, &mut failed));
                dirs.push(photos);
            }
        }
    }
    dirs
}

fn inspect_dir(dir: &Path, failed: &mut impl FnMut(&Error, &Path)) -> bool {
    match photo_dir(dir) {
        Ok(present) => present,
        Err(error) => {
            failed(&error, dir);
            false
        }
    }
}

fn photo_subdirs(dir: &Path, failed: &mut impl FnMut(&Error, &Path)) -> Vec<PathBuf> {
    if !inspect_dir(dir, failed) {
        return Vec::new();
    }
    match cleanup::entries(dir) {
        Ok(entries) => entries
            .into_iter()
            .filter_map(|entry| match entry.file_type() {
                Ok(ty) if ty.is_dir() => {
                    let path = entry.path();
                    inspect_dir(&path, failed).then_some(path)
                }
                Ok(_) => None,
                Err(error) => {
                    let path = entry.path();
                    failed(&Error::io_at(&path, error), &path);
                    None
                }
            })
            .collect(),
        Err(error) => {
            failed(&error, dir);
            Vec::new()
        }
    }
}

/// How long a meeting's folder must stay gone before the startup sweep removes
/// its readable playback copy (two-phase sweep).
pub const PLAYBACK_ORPHAN_GRACE: chrono::TimeDelta = chrono::TimeDelta::hours(24);

/// Sweeps caches belonging to the opening profile against its open library.
pub fn sweep_profile_caches(lib: &Library, data_dir: &Path, cache_dir: &Path) {
    sweep_profile_caches_at(lib, data_dir, cache_dir, broscribe_core::schema::now());
}

/// [`sweep_profile_caches`] evaluated at `now`.
pub fn sweep_profile_caches_at(
    lib: &Library,
    data_dir: &Path,
    cache_dir: &Path,
    now: chrono::DateTime<chrono::FixedOffset>,
) {
    if !lib.profile_location_confirmed() {
        return;
    }
    let log = |error: &Error, path: &Path| {
        tracing::warn!(%error, path = %path.display(), "could not sweep profile cache");
    };
    if let Err(error) = lib.admit(|| {
        let playback = match playback_dir(cache_dir) {
            Ok(dir) => dir,
            Err(error) => {
                log(&error, cache_dir);
                None
            }
        };
        let photos = photo_dirs(data_dir, is_writer_photo_account, log);
        if playback.is_none() && photos.is_empty() {
            return Ok(());
        }
        let pending = cleanup::pending_entries(lib.root())?;
        if let Some(dir) = playback
            && let Err(error) = sweep_playback(lib, cache_dir, &pending, now)
        {
            log(&error, &dir);
        }
        let referenced = BTreeSet::new();
        for dir in photos {
            if dir
                .parent()
                .is_some_and(|parent| parent.ends_with(PHOTOS_DIR))
                && !dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(canonical_generation)
            {
                continue;
            }
            let result = sweep_files(&dir, &referenced, |name| {
                name.strip_suffix(".img")
                    .and_then(|stem| PersonId::parse(stem).ok())
                    .is_some_and(|id| {
                        !cleanup::present_or_unknown(&lib.person_dir(&id))
                            && !pending.iter().any(|entry| {
                                matches!(
                                    &entry.target,
                                    Target::Person(person) | Target::Voice(person) | Target::Readings(person)
                                        if person == &id
                                )
                            })
                    })
            });
            if let Err(error) = result {
                log(&error, &dir);
            }
        }
        Ok(())
    }) {
        log(&error, lib.root());
    }
}

/// Removes this profile's playback caches whose ledger owner is gone from
/// the open library in two phases: the first sweep that finds the meeting
/// folder absent records `orphan_since` on the cache ledger; a later sweep
/// removes eligible readable-named copies only once the folder has remained
/// absent for at least [`PLAYBACK_ORPHAN_GRACE`] (24 h). If the meeting folder
/// reappears (even partially without `meeting.json`), `orphan_since` is cleared
/// and the copy stays. A damaged ledger blocks only its own meeting.
fn sweep_playback(
    lib: &Library,
    cache_dir: &Path,
    pending: &[cleanup::PendingEntry],
    now: chrono::DateTime<chrono::FixedOffset>,
) -> Result<()> {
    use broscribe_core::ledger::{self, Kind, Owner, PlaybackSweepEntry, Store, Stores};
    let Some(root) = cleanup::StoreRoot::open(cache_dir)? else {
        return Ok(());
    };
    let stores = Stores::of(lib.root(), Some(cache_dir), None);
    ledger::migrate_profile(lib, &stores)?;
    let store = Store::cache(cache_dir, lib.root());
    let peer_playback = store.peer_playback_paths();
    let mut first_error = None;
    for owner in store.owners()? {
        let Owner::Meeting(id) = &owner else {
            continue;
        };
        let absent = matches!(lib.meeting_folder_absent(id), Ok(true))
            && !lifecycle::deletion_pending(lib, id).unwrap_or(true)
            && !pending
                .iter()
                .any(|entry| entry.target.meeting() == Some(id));
        let own = store.file(&owner);
        if store.awaiting_repair(&own) {
            continue;
        }
        let mut listed = match store.read(&owner) {
            Ok(Some(listed)) => listed,
            Ok(None) => continue,
            Err(_) => continue,
        };
        if !absent {
            if listed.orphan_since.take().is_some()
                && let Err(error) = store.write(&listed)
            {
                first_error.get_or_insert(error);
            }
            continue;
        }
        match listed.orphan_since {
            None => {
                listed.orphan_since = Some(now);
                if let Err(error) = store.write(&listed) {
                    first_error.get_or_insert(error);
                }
                continue;
            }
            Some(since) if now.signed_duration_since(since) < PLAYBACK_ORPHAN_GRACE => {
                continue;
            }
            Some(_) => {}
        }
        let own_mark = match ledger::file_mark(&own) {
            Ok(mark) => mark,
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            Err(error) => {
                first_error.get_or_insert(error);
                continue;
            }
        };
        let repair = ledger::repair_file(&own);
        let repair_mark = match ledger::file_mark(&repair) {
            Ok(mark) => Some(mark),
            Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                first_error.get_or_insert(error);
                continue;
            }
        };
        let mut kept = false;
        for entry in &listed.entries {
            if entry.kind != Kind::PlaybackCache {
                kept = true;
                continue;
            }
            let result = match store.playback_sweep_entry(&listed, entry, &peer_playback) {
                PlaybackSweepEntry::Missing => Ok(()),
                PlaybackSweepEntry::Eligible => root
                    .remove_file(&store.resolve(entry), &entry.mark)
                    .map(|_| ()),
                PlaybackSweepEntry::Keep(_) => {
                    kept = true;
                    Ok(())
                }
            };
            if let Err(error) = result {
                kept = true;
                first_error.get_or_insert(error);
            }
        }
        if !kept {
            // A met repair obligation goes first, then its ledger.
            if let Some(mark) = repair_mark {
                root.remove_file(&repair, &mark)?;
            }
            root.remove_file(&own, &own_mark)?;
        }
    }
    first_error.map_or(Ok(()), Err)
}

fn is_writer_photo_account(provider: IntegrationId, path: &Path) -> bool {
    provider == IntegrationId::MicrosoftGraph
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| AccountId::parse(name).is_ok())
}

fn playback_dir(cache_dir: &Path) -> Result<Option<PathBuf>> {
    let dir = cache_dir.join(PLAYBACK_CACHE_DIR);
    Ok(
        (photo_dir(cache_dir)? && photo_dir(&dir)? && !cleanup::entries(&dir)?.is_empty())
            .then_some(dir),
    )
}

fn sweep_files(
    dir: &Path,
    referenced: &BTreeSet<PathBuf>,
    stale: impl Fn(&str) -> bool,
) -> Result<()> {
    let mut first_error = None;
    for entry in cleanup::entries(dir)? {
        let path = entry.path();
        if entry.file_name().to_str().is_some_and(&stale)
            && let Err(error) = (|| {
                if cleanup::regular_file(&path)?
                    && cleanup::canonical_if_present(&path)?
                        .is_some_and(|identity| !referenced.contains(&identity))
                {
                    cleanup::remove_file(&path)?;
                }
                Ok(())
            })()
        {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

fn photo_dir(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !broscribe_platform::release_layout::is_reparse(&meta) => {
            Ok(true)
        }
        Ok(_) => Err(cleanup::unproven(
            path,
            "expected an ordinary cache directory",
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::io_at(path, error)),
    }
}

#[cfg(test)]
pub(crate) fn forget_test_photos(data_dir: &Path, id: &str) -> Result<()> {
    let tmp = tempfile::tempdir().map_err(|error| Error::io("test library", error))?;
    let lib = Library::open(tmp.path())?;
    with_forget(
        &lib,
        data_dir,
        ForgetSubject::Reference(id),
        false,
        || Ok(()),
        |_, _, _| Ok(()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::MeetingId;
    use broscribe_core::cleanup::Doubt;
    use broscribe_core::ledger::{Kind, Owner, Store};
    use broscribe_core::ops::playback_cache_path;
    use broscribe_core::schema::{self, Handling, Meeting, Recording, RecordingState, Source};

    fn write_fixture(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"synthetic fixture").unwrap();
    }

    fn recording(path: PathBuf) -> Recording {
        Recording {
            state: RecordingState::Available,
            handling: Handling::Reference,
            path,
            original_path: None,
            sha256: schema::sha256_hex(b"fixture recording"),
            bytes: 17,
            source_sha256: None,
            sources: Vec::new(),
            retention_override: None,
            delete_after: None,
        }
    }

    fn save_recording(lib: &Library, rec: Recording) -> Meeting {
        let mut meeting =
            Meeting::new(lib.new_meeting_id().unwrap(), Source::Import, schema::now());
        meeting.recording = Some(rec);
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        meeting
    }

    fn list(cache: &Path, lib: &Library, meeting: &MeetingId, file: &Path) {
        Store::cache(cache, lib.root())
            .record(&Owner::Meeting(meeting.clone()), file, Kind::PlaybackCache)
            .unwrap();
    }

    /// The sweep removes only readable-named playback caches whose ledger owner
    /// is gone from the open library, and nothing else: not a legacy 64-hex
    /// WAV, not a cache of an existing meeting, not one that changed since it
    /// was made, not one no ledger lists, and not one listed for another
    /// library (R27A-3, R27C-2).
    #[test]
    fn r35_sweep_removes_only_listed_caches_whose_owner_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lib = Library::open(root.join("library")).unwrap();
        let other = Library::open(root.join("other-library")).unwrap();
        let cache = root.join("cache");
        let started = schema::now();
        let readable = |key| {
            broscribe_core::ops::playback_cache_candidate(
                &cache,
                started,
                &schema::sha256_hex(key),
                1,
            )
            .unwrap()
        };
        let legacy = playback_cache_path(&cache, &schema::sha256_hex(b"legacy"));
        let [live, gone, changed, unlisted, elsewhere] = [
            b"live" as &[u8],
            b"gone",
            b"changed",
            b"unlisted",
            b"elsewhere",
        ]
        .map(readable);
        for file in [&live, &gone, &legacy, &changed, &unlisted, &elsewhere] {
            write_fixture(file);
        }
        let kept = save_recording(&lib, recording(root.join("incoming.wav")));
        let deleted = MeetingId::parse("m-00dead").unwrap();
        list(&cache, &lib, &kept.id, &live);
        for file in [&gone, &legacy, &changed] {
            list(&cache, &lib, &deleted, file);
        }
        fs::write(&changed, b"changed since it was made").unwrap();
        list(&cache, &other, &deleted, &elsewhere);
        list(&cache, &lib, &deleted, &elsewhere);

        let t0 = schema::now();
        sweep_profile_caches_at(&lib, &root.join("data"), &cache, t0);
        assert!(
            gone.is_file(),
            "phase 1 records orphan_since without deleting"
        );
        sweep_profile_caches_at(&lib, &root.join("data"), &cache, t0 + PLAYBACK_ORPHAN_GRACE);

        assert!(!gone.exists());
        for file in [&live, &legacy, &changed, &unlisted, &elsewhere] {
            assert!(file.is_file(), "lost {}", file.display());
        }
    }

    #[test]
    fn r43_startup_sweep_keeps_a_legacy_meetings_cache_reference() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lib = Library::open(root.join("library")).unwrap();
        let cache = root.join("cache");
        let file = playback_cache_path(&cache, &schema::sha256_hex(b"legacy"));
        write_fixture(&file);
        let gone = MeetingId::parse("m-00dead").unwrap();
        list(&cache, &lib, &gone, &file);
        save_recording(&lib, recording(file.clone()));

        sweep_profile_caches(&lib, &root.join("data"), &cache);

        assert!(file.is_file());
        assert!(
            Store::cache(&cache, lib.root())
                .file(&Owner::Meeting(gone))
                .is_file()
        );
    }

    #[test]
    fn r43_startup_sweep_clears_a_restored_cache_ledger_and_its_repair_obligation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lib = Library::open(root.join("library")).unwrap();
        let cache = root.join("cache");
        let data = root.join("data");
        let rec = recording(root.join("incoming.wav"));
        let meeting = save_recording(&lib, rec.clone());
        let playback = broscribe_core::ops::playback_cache_candidate(
            &cache,
            meeting.started_at,
            &rec.sha256,
            1,
        )
        .unwrap();
        write_fixture(&playback);
        list(&cache, &lib, &meeting.id, &playback);
        let store = Store::cache(&cache, lib.root());
        let ledger = store.file(&Owner::Meeting(meeting.id.clone()));
        let repair = broscribe_core::ledger::repair_file(&ledger);
        let original = fs::read(&ledger).unwrap();
        fs::write(&ledger, b"{ torn").unwrap();
        lib.write(|tx| {
            let mut removal = Removal::new(Target::Meeting(meeting.id.clone()), None, &ledger);
            removal.doubt(&ledger, Doubt::RestoreLedger);
            let pending = cleanup::put_pending(tx, &removal.pending().unwrap())?;
            cleanup::dismiss(tx, &pending)
        })
        .unwrap();
        lib.write(|_| {
            fs::rename(
                lib.meeting_dir(&meeting.id)?,
                root.join("moved-out-meeting"),
            )
            .map_err(|error| Error::io_at(root, error))
        })
        .unwrap();

        sweep_profile_caches(&lib, &data, &cache);
        assert!(repair.is_file() && ledger.is_file() && playback.is_file());
        assert!(store.awaiting_repair(&ledger));

        fs::write(&ledger, original).unwrap();
        assert!(!store.awaiting_repair(&ledger));
        let t0 = schema::now();
        sweep_profile_caches_at(&lib, &data, &cache, t0);
        assert!(playback.is_file(), "phase 1 keeps copy during 24 h grace");
        sweep_profile_caches_at(&lib, &data, &cache, t0 + PLAYBACK_ORPHAN_GRACE);
        assert!(!repair.exists() && !ledger.exists() && !playback.exists());
    }

    #[test]
    fn r31_sweep_only_removes_writer_photo_layouts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lib = Library::open(root.join("library")).unwrap();
        let data = root.join("data");
        let accounts = data.join("integrations/microsoft-graph/accounts");
        let handle = "a".repeat(32);
        let unknown = accounts.join("manual-backup/photos/1/p-123456.img");
        let orphan = accounts.join(handle).join("photos/1/p-123456.img");
        for file in [&unknown, &orphan] {
            write_fixture(file);
        }

        sweep_profile_caches(&lib, &data, &root.join("cache"));

        assert!(unknown.is_file());
        assert!(!orphan.exists());
    }

    #[test]
    fn r31_sweep_keeps_playback_while_meeting_restore_is_pending() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lib = Library::open(root.join("library")).unwrap();
        let cache = root.join("cache");
        let rec = recording(root.join("incoming.wav"));
        let playback = playback_cache_path(&cache, &rec.sha256);
        write_fixture(&playback);
        let meeting = save_recording(&lib, rec);
        list(&cache, &lib, &meeting.id, &playback);
        let dir = lib.meeting_dir(&meeting.id).unwrap();
        lib.write(|tx| {
            let mut removal = Removal::new(Target::Meeting(meeting.id), None, &dir);
            removal.doubt(&dir, Doubt::RestoreMeeting);
            cleanup::put_pending(tx, &removal.pending().unwrap())?;
            fs::rename(&dir, root.join("restore-in-progress")).unwrap();
            Ok(())
        })
        .unwrap();

        sweep_profile_caches(&lib, &root.join("data"), &cache);

        assert!(playback.is_file());
    }

    #[test]
    fn r56_startup_sweep_cleans_readable_playback_after_manual_folder_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cache = root.join("cache");
        let data = root.join("data");
        let lib = Library::open(root.join("library"))
            .unwrap()
            .with_playback_cache(&cache);
        let rec = recording(root.join("incoming.wav"));
        let meeting = save_recording(&lib, rec.clone());
        let readable = broscribe_core::ops::playback_cache_candidate(
            &cache,
            meeting.started_at,
            &rec.sha256,
            1,
        )
        .unwrap();
        let legacy = playback_cache_path(&cache, &rec.sha256);
        write_fixture(&readable);
        write_fixture(&legacy);
        list(&cache, &lib, &meeting.id, &readable);
        list(&cache, &lib, &meeting.id, &legacy);

        // Damage the meeting's library ledger, record refusal, remove folder manually, repair index.
        let lib_store = Store::library(lib.root());
        let damaged = lib_store.file(&Owner::Meeting(meeting.id.clone()));
        fs::write(&damaged, b"{ damaged").unwrap();
        lib.write(|tx| {
            let mut removal = Removal::new(Target::Meeting(meeting.id.clone()), None, &damaged);
            removal.doubt(&damaged, Doubt::RestoreLedger);
            cleanup::put_pending(tx, &removal.pending().unwrap())?;
            Ok(())
        })
        .unwrap();
        let dir = lib.meeting_dir(&meeting.id).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        let repair = lib
            .write(broscribe_core::index::Index::repair_pending)
            .unwrap();
        assert_eq!(repair.removed, 1);
        assert!(readable.is_file() && legacy.is_file());

        // Two-phase startup sweep: first pass records orphan_since and leaves
        // the readable copy; a pass ≥ 24 h later removes it while keeping the
        // legacy 64-hex copy.
        let t0 = schema::now();
        sweep_profile_caches_at(&lib, &data, &cache, t0);
        assert!(
            readable.is_file(),
            "first sweep must record orphan_since without removing the copy"
        );
        sweep_profile_caches_at(
            &lib,
            &data,
            &cache,
            t0 + chrono::TimeDelta::hours(23) + chrono::TimeDelta::minutes(59),
        );
        assert!(
            readable.is_file(),
            "copy must stay until the meeting has been gone for 24 hours"
        );
        sweep_profile_caches_at(&lib, &data, &cache, t0 + PLAYBACK_ORPHAN_GRACE);
        assert!(
            !readable.exists(),
            "readable playback copy must be swept after 24 h orphan grace"
        );
        assert!(legacy.is_file(), "legacy 64-hex WAV must stay on disk");
    }

    #[test]
    fn r57_two_phase_sweep_preserves_copy_during_partial_restore_and_clears_orphan_since() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cache = root.join("cache");
        let data = root.join("data");
        let lib = Library::open(root.join("library"))
            .unwrap()
            .with_playback_cache(&cache);
        let rec = recording(root.join("incoming.wav"));
        let meeting = save_recording(&lib, rec.clone());
        let readable = broscribe_core::ops::playback_cache_candidate(
            &cache,
            meeting.started_at,
            &rec.sha256,
            1,
        )
        .unwrap();
        write_fixture(&readable);
        list(&cache, &lib, &meeting.id, &readable);

        let dir = lib.meeting_dir(&meeting.id).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        let t0 = schema::now();
        let store = Store::cache(&cache, lib.root());
        let owner = Owner::Meeting(meeting.id.clone());

        // Phase 1: folder is gone -> records orphan_since, keeps readable copy.
        sweep_profile_caches_at(&lib, &data, &cache, t0);
        assert!(readable.is_file());
        assert_eq!(store.read(&owner).unwrap().unwrap().orphan_since, Some(t0));

        // Person starts restoring the folder (notes restored before meeting.json).
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("meeting.md"), b"# Restoring\n").unwrap();
        sweep_profile_caches_at(
            &lib,
            &data,
            &cache,
            t0 + PLAYBACK_ORPHAN_GRACE + chrono::TimeDelta::hours(12),
        );
        assert!(
            readable.is_file(),
            "partially restored folder must keep its readable playback copy"
        );
        assert_eq!(
            store.read(&owner).unwrap().unwrap().orphan_since,
            None,
            "returning folder clears orphan_since"
        );

        // Removing the folder again restarts the 24 h grace window from t1.
        fs::remove_dir_all(&dir).unwrap();
        let t1 = t0 + chrono::TimeDelta::hours(48);
        sweep_profile_caches_at(&lib, &data, &cache, t1);
        assert!(readable.is_file());
        assert_eq!(store.read(&owner).unwrap().unwrap().orphan_since, Some(t1));

        sweep_profile_caches_at(&lib, &data, &cache, t1 + PLAYBACK_ORPHAN_GRACE);
        assert!(!readable.exists());
    }
}
