//! One-time notice for recordings created before the ledger upgrade.
//!
//! BroScribe never removes pre-upgrade audio. When a Storage rule other than
//! Keep forever is set and older library-owned recordings exist, Activity shows
//! a single notice per profile and library with **Show folder** and **OK**.
//! Only a small shown/dismissed record is stored in the profile data directory
//! (`activity/cleanup-receipt-older-recordings-<key>.json`).

use std::{
    collections::HashSet,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use serde::{Deserialize, Serialize};

use super::{Entry, Kind, Ledger, Owner, Store};
use crate::{
    Error, Library, MeetingId, Result, activity, cleanup,
    config::{Config, Retention},
    fsutil, lifecycle,
    schema::RecordingState,
};

pub const ROW: &str = "storage-older-recordings";
pub const SCOPE_WORDS: &str = "Applies to recordings made after you updated BroScribe.";
const NOTICE_KIND: &str = "older-recordings";

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
struct NoticeState {
    #[serde(default)]
    shown: bool,
    #[serde(default)]
    dismissed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checked_stamp: Option<String>,
}

/// Content of the one-time Activity notice when it should be shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Notice {
    /// Exact count of older recordings on disk when it could be determined
    /// cheaply; `None` when older recordings exist but an exact count is
    /// uncertain.
    pub count: Option<usize>,
}

impl Notice {
    pub fn words(self) -> String {
        match self.count {
            Some(1) => "Your Storage rule applies to recordings made after you updated BroScribe. 1 older recording stays on your disk; delete it yourself if you no longer need it.".into(),
            Some(n) => format!(
                "Your Storage rule applies to recordings made after you updated BroScribe. {n} older recordings stay on your disk; delete them yourself if you no longer need them."
            ),
            None => "Your Storage rule applies to recordings made after you updated BroScribe. Older recordings stay on your disk; delete them yourself if you no longer need them.".into(),
        }
    }
}

fn read_notice_state_at(path: &Path) -> Result<NoticeState> {
    if !cleanup::present(path)? {
        return Ok(NoticeState::default());
    }
    if !cleanup::regular_file(path)? {
        return Err(Error::InvalidInput(
            "Invalid older recordings notice".into(),
        ));
    }
    match fsutil::read_json::<NoticeState>(path) {
        Ok(state) => Ok(state),
        Err(Error::NotFound(_)) => Ok(NoticeState::default()),
        Err(error) => Err(error),
    }
}

fn write_notice_state_at(path: &Path, state: &NoticeState) -> Result<()> {
    let bytes = serde_json::to_vec(state).map_err(|error| {
        Error::Internal(format!("Serializing older recordings notice: {error}"))
    })?;
    fsutil::write_atomic_with_mode(path, &bytes, Some(0o600))
}

fn save_unshown_state(path: &Path, next: NoticeState) -> Result<Option<Notice>> {
    let _lock = activity::lock_activity_dir(path)?;
    let latest = read_notice_state_at(path)?;
    if latest.dismissed {
        return Ok(None);
    }
    if latest.shown {
        return Ok(Some(Notice {
            count: latest.count,
        }));
    }
    write_notice_state_at(path, &next)?;
    Ok(next.shown.then_some(Notice { count: next.count }))
}

/// Returns the one-time Activity notice for this profile and library when a
/// deletion Storage rule is active, the notice has not been dismissed, and
/// older recordings exist on disk.
///
/// Never reads or hashes audio files. Once shown, dismissed, or found empty for
/// the current library inventory stamp, routine Activity refreshes avoid
/// rereading ledgers or meeting records until the library changes.
pub fn discover_notice(lib: &Library, config: &Config) -> Result<Option<Notice>> {
    if config.retention == Retention::KeepForever {
        return Ok(None);
    }
    let Some(path) = activity::profile_activity_path(lib, NOTICE_KIND) else {
        return Ok(None);
    };
    let state = read_notice_state_at(&path)?;
    if state.dismissed {
        return Ok(None);
    }
    if state.shown {
        return Ok(Some(Notice { count: state.count }));
    }

    let stamp = inventory_stamp(lib)?;
    if let Some(stamp) = &stamp
        && state.checked_stamp.as_deref() == Some(stamp.as_str())
    {
        return Ok(None);
    }

    let count = match count_older_recordings(lib)? {
        OlderCount::None { uncertain } => {
            if !uncertain && let Some(stamp) = stamp {
                return save_unshown_state(
                    &path,
                    NoticeState {
                        shown: false,
                        dismissed: false,
                        count: None,
                        checked_stamp: Some(stamp),
                    },
                );
            }
            return Ok(None);
        }
        OlderCount::Exact(n) => Some(n),
        OlderCount::AtLeastOne => None,
    };

    save_unshown_state(
        &path,
        NoticeState {
            shown: true,
            dismissed: false,
            count,
            checked_stamp: None,
        },
    )
}

/// Dismisses the one-time Activity notice forever for this profile and library.
/// Touches nothing in the library.
pub fn dismiss_notice(lib: &Library) -> Result<()> {
    let Some(path) = activity::profile_activity_path(lib, NOTICE_KIND) else {
        return Ok(());
    };
    let _lock = activity::lock_activity_dir(&path)?;
    write_notice_state_at(
        &path,
        &NoticeState {
            shown: true,
            dismissed: true,
            count: None,
            checked_stamp: None,
        },
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OlderCount {
    None { uncertain: bool },
    Exact(usize),
    AtLeastOne,
}

#[cfg(test)]
thread_local! {
    static COUNT_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LEDGER_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MEETING_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn push_mtime(buf: &mut Vec<u8>, meta: Option<&fs::Metadata>) {
    match meta.and_then(|m| m.modified().ok()) {
        Some(time) => {
            let (tag, dur) = match time.duration_since(UNIX_EPOCH) {
                Ok(d) => (1u8, d),
                Err(e) => (2u8, e.duration()),
            };
            buf.push(tag);
            buf.extend_from_slice(&dur.as_secs().to_le_bytes());
            buf.extend_from_slice(&dur.subsec_nanos().to_le_bytes());
        }
        None => buf.push(0),
    }
}

fn push_entry_tag(buf: &mut Vec<u8>, entry: &fs::DirEntry) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirEntryExt as _;
        buf.extend_from_slice(&entry.ino().to_le_bytes());
    }
    #[cfg(not(unix))]
    {
        let meta = entry.metadata().ok();
        buf.extend_from_slice(&meta.as_ref().map_or(0u64, fs::Metadata::len).to_le_bytes());
        push_mtime(buf, meta.as_ref());
    }
}

/// Cheap directory-level fingerprint of `.ledger/` and meeting folders.
/// Reads no ledger, meeting or audio file contents. Returns `None` when a
/// directory cannot be read so transient errors are not cached as empty.
fn inventory_stamp(lib: &Library) -> Result<Option<String>> {
    let mut buf = Vec::new();
    let store = Store::library(lib.root());

    match fs::read_dir(&store.dir) {
        Ok(entries) => {
            buf.extend_from_slice(b"ledger:present\0");
            push_mtime(&mut buf, fs::metadata(&store.dir).ok().as_ref());
            let mut items = Vec::new();
            for entry in entries {
                let Ok(entry) = entry else {
                    return Ok(None);
                };
                let name = entry.file_name();
                items.push((name, entry));
            }
            items.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, entry) in items {
                buf.extend_from_slice(name.as_encoded_bytes());
                buf.push(0);
                push_entry_tag(&mut buf, &entry);
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            buf.extend_from_slice(b"ledger:absent\0");
        }
        Err(_) => return Ok(None),
    }

    let mut unreadable = Vec::new();
    let Ok(dirs) = lib.scan_meeting_folders(&mut unreadable) else {
        return Ok(None);
    };
    if !unreadable.is_empty() {
        return Ok(None);
    }
    // Invalidate empty scans made before restored, unlisted audio was checked.
    buf.extend_from_slice(b"meetings:v2\0");
    let mut last_month: Option<&Path> = None;
    for dir in &dirs {
        if let Some(month) = dir.parent()
            && last_month != Some(month)
        {
            push_mtime(&mut buf, fs::metadata(month).ok().as_ref());
            last_month = Some(month);
        }
        let rel = dir.strip_prefix(lib.root()).unwrap_or(dir);
        buf.extend_from_slice(rel.as_os_str().as_encoded_bytes());
        buf.push(0);
        // Restoring audio into an existing meeting need not touch its ledger.
        push_mtime(&mut buf, fs::metadata(dir).ok().as_ref());
    }
    Ok(Some(crate::schema::sha256_hex(&buf)))
}

// Migration records the meeting folder even when its audio is missing.
// The folder can later regain that legacy recording without a ledger update.
fn needs_folder_scan(ledger: &Ledger) -> bool {
    ledger.only_jobs()
        || (ledger.migrated
            && !ledger
                .entries
                .iter()
                .any(|entry| entry.kind == Kind::Recording))
}

fn count_older_recordings(lib: &Library) -> Result<OlderCount> {
    #[cfg(test)]
    COUNT_SCANS.with(|count| count.set(count.get() + 1));
    let store = Store::library(lib.root());
    let mut unreadable = Vec::new();
    let dirs = lib.scan_meeting_folders(&mut unreadable)?;
    let mut uncertain = !unreadable.is_empty();
    let mut count = 0usize;
    let mut handled_ledgers = HashSet::new();

    match fs::read_dir(&store.dir) {
        Ok(entries) => {
            for entry in entries {
                let Ok(entry) = entry else {
                    uncertain = true;
                    continue;
                };
                let name = entry.file_name();
                let Some(Owner::Meeting(id)) = name
                    .to_str()
                    .and_then(|s| s.strip_suffix(".json"))
                    .and_then(Owner::parse)
                else {
                    continue;
                };
                #[cfg(test)]
                LEDGER_READS.with(|reads| reads.set(reads.get() + 1));
                let Ok(bytes) = fs::read(entry.path()) else {
                    uncertain = true;
                    handled_ledgers.insert(id);
                    continue;
                };
                let Ok(ledger) = serde_json::from_slice::<Ledger>(&bytes) else {
                    uncertain = true;
                    handled_ledgers.insert(id);
                    continue;
                };
                if needs_folder_scan(&ledger) {
                    continue;
                }
                handled_ledgers.insert(id.clone());
                if ledger.entries.iter().any(|item| {
                    item.kind == Kind::Recording
                        && super::is_legacy_entry(&ledger, item)
                        && legacy_file_present(lib, &store, &id, item, &dirs)
                }) {
                    count += 1;
                }
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(Error::io_at(&store.dir, error)),
    }

    // Check folders without recording evidence from a current ledger.
    let mut counted_unledgered = HashSet::new();
    for dir in &dirs {
        if let Some(id) = lifecycle::meeting_id_of_folder(dir)
            && handled_ledgers.contains(&id)
        {
            continue;
        }
        #[cfg(test)]
        MEETING_READS.with(|reads| reads.set(reads.get() + 1));
        let meeting = match lib.load_meeting_candidate_without_segments(dir) {
            Ok(Some(meeting)) => meeting,
            Ok(None) => continue,
            Err(_) => {
                uncertain = true;
                continue;
            }
        };
        if handled_ledgers.contains(&meeting.id) || !counted_unledgered.insert(meeting.id.clone()) {
            continue;
        }
        if meeting
            .recording
            .as_ref()
            .is_none_or(|r| r.state == RecordingState::Deleted)
        {
            continue;
        }
        let Some(main) = lifecycle::owned_recording_file(dir, &meeting) else {
            continue;
        };
        if !matches!(cleanup::regular_file(&main), Ok(true)) {
            continue;
        }
        let owner = Owner::Meeting(meeting.id.clone());
        if store.awaiting_repair(&store.file(&owner)) {
            uncertain = true;
            continue;
        }
        match store.read(&owner) {
            Ok(Some(ledger)) if !needs_folder_scan(&ledger) => {
                if ledger
                    .entries
                    .iter()
                    .any(|e| e.kind == Kind::Recording && super::is_legacy_entry(&ledger, e))
                {
                    count += 1;
                }
            }
            Ok(_) => count += 1,
            Err(_) => uncertain = true,
        }
    }

    Ok(if count == 0 {
        OlderCount::None { uncertain }
    } else if uncertain {
        OlderCount::AtLeastOne
    } else {
        OlderCount::Exact(count)
    })
}

fn legacy_file_present(
    lib: &Library,
    store: &Store,
    id: &MeetingId,
    entry: &Entry,
    dirs: &[PathBuf],
) -> bool {
    let recorded = store.resolve(entry);
    if matches!(cleanup::regular_file(&recorded), Ok(true)) {
        return true;
    }
    dirs.iter()
        .filter(|dir| lifecycle::meeting_id_of_folder(dir).as_ref() == Some(id))
        .any(|dir| {
            let Ok(Some(meeting)) = lib.load_meeting_candidate_without_segments(dir) else {
                return false;
            };
            meeting.id == *id
                && lifecycle::owned_recording_file(dir, &meeting)
                    .is_some_and(|path| matches!(cleanup::regular_file(&path), Ok(true)))
        })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{
        activity,
        process::ProcessProbe,
        schema::{self, Handling, Meeting, ProcessingStatus, Recording, RecordingState, Source},
    };

    struct Idle;
    impl ProcessProbe for Idle {
        fn is_alive(&self, _pid: u32) -> bool {
            false
        }
        fn current_pid(&self) -> u32 {
            1
        }
    }

    fn sample_meeting(id: MeetingId, title: &str) -> Meeting {
        let mut meeting = Meeting::new(
            id,
            Source::Import,
            schema::now() - chrono::Duration::days(5),
        );
        meeting.title = Some(title.into());
        meeting.segments = vec![
            serde_json::from_value(serde_json::json!({
                "id": 0, "track": "t0", "start": 0.0, "end": 1.0, "text": "synthetic"
            }))
            .unwrap(),
        ];
        meeting.processing.status = ProcessingStatus::Done;
        meeting.recording = Some(Recording {
            path: PathBuf::from("audio.m4a"),
            handling: Handling::Copy,
            state: RecordingState::Available,
            original_path: None,
            sha256: "a".repeat(64),
            source_sha256: None,
            bytes: 4096,
            retention_override: None,
            delete_after: None,
            sources: Vec::new(),
        });
        meeting
    }

    fn make_meeting(lib: &Library, title: &str, legacy: bool) -> (MeetingId, PathBuf) {
        let id = lib.new_meeting_id().unwrap();
        let meeting = sample_meeting(id.clone(), title);
        let dir = lib
            .write(|tx| {
                let dir = tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                Ok(dir)
            })
            .unwrap();
        let audio = dir.join("audio.m4a");
        fs::write(&audio, vec![0x5Au8; 4096]).unwrap();
        let store = Store::library(lib.root());
        let owner = Owner::Meeting(id.clone());
        store.record(&owner, &audio, Kind::Recording).unwrap();
        if legacy {
            store
                .update(&owner, |ledger| {
                    ledger
                        .entries
                        .iter_mut()
                        .for_each(|e| e.legacy = Some(true));
                })
                .unwrap();
        }
        (id, audio)
    }

    #[test]
    fn r62_notice_shown_once_when_rule_set_and_dismissed_forever() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let lib = Library::open(tmp.path().join("library"))
            .unwrap()
            .with_cleanup_profile(&data);
        let mut config = Config::default();
        config.library = Some(lib.root().to_path_buf());
        config.retention = Retention::KeepForever;
        config.save(&data).unwrap();

        for index in 0..10 {
            make_meeting(&lib, &format!("Current meeting {index}"), false);
        }

        // Keep forever with no older recordings: never shown, zero scans.
        cleanup::reset_hash_reads();
        COUNT_SCANS.with(|count| count.set(0));
        MEETING_READS.with(|count| count.set(0));
        let snap = activity::snapshot(&lib, &Idle, schema::now()).unwrap();
        assert!(!snap.items.iter().any(|item| item.id == ROW));
        assert_eq!(COUNT_SCANS.with(std::cell::Cell::get), 0);

        // Add 2 older recordings while Keep forever: still never shown.
        let (_older_a, _audio_a) = make_meeting(&lib, "Legacy meeting A", true);
        let (_older_b, _audio_b) = make_meeting(&lib, "Legacy meeting B", true);
        let snap = activity::snapshot(&lib, &Idle, schema::now()).unwrap();
        assert!(!snap.items.iter().any(|item| item.id == ROW));
        assert_eq!(COUNT_SCANS.with(std::cell::Cell::get), 0);

        // Switch to a deletion rule: notice appears once with exact count, no audio reads,
        // no meeting.json reads for ledgered meetings, and subsequent refreshes do not rescan.
        config.retention = Retention::DeleteAfterDays { days: 30 };
        config.save(&data).unwrap();
        cleanup::reset_hash_reads();
        COUNT_SCANS.with(|count| count.set(0));
        MEETING_READS.with(|count| count.set(0));

        for _ in 0..5 {
            let snap = activity::snapshot(&lib, &Idle, schema::now()).unwrap();
            let row = snap
                .items
                .iter()
                .find(|item| item.id == ROW)
                .expect("notice row shown");
            assert_eq!(row.label, "Older recordings");
            assert_eq!(
                row.progress.words,
                "Your Storage rule applies to recordings made after you updated BroScribe. 2 older recordings stay on your disk; delete them yourself if you no longer need them."
            );
            assert_eq!(
                row.actions,
                vec![activity::ActivityAction::cli(
                    activity::ActivityVerb::Cancel,
                    ["cleanup", "dismiss", ROW]
                )]
            );
            let details = snap.cleanup_details.get(ROW).expect("Show folder metadata");
            assert!(details.text.is_empty());
            assert_eq!(details.folder.as_deref(), Some(lib.root()));
        }
        assert_eq!(cleanup::hash_reads(), 0, "no audio reads");
        assert_eq!(
            MEETING_READS.with(std::cell::Cell::get),
            0,
            "migrated library never reads meeting.json for ledgered meetings"
        );
        assert_eq!(
            COUNT_SCANS.with(std::cell::Cell::get),
            1,
            "counted once when deciding to show, never per snapshot"
        );

        // Switching back to Keep forever hides the notice.
        config.retention = Retention::KeepForever;
        config.save(&data).unwrap();
        let snap = activity::snapshot(&lib, &Idle, schema::now()).unwrap();
        assert!(!snap.items.iter().any(|item| item.id == ROW));

        // Switching to a deletion rule again shows it until OK dismisses it.
        config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        config.save(&data).unwrap();
        let snap = activity::snapshot(&lib, &Idle, schema::now()).unwrap();
        assert!(snap.items.iter().any(|item| item.id == ROW));

        // OK dismisses forever across future snapshots and policy changes.
        dismiss_notice(&lib).unwrap();
        COUNT_SCANS.with(|count| count.set(0));
        for retention in [
            Retention::DeleteImmediately {
                wait_until_named: false,
            },
            Retention::DeleteAfterDays { days: 7 },
        ] {
            config.retention = retention;
            config.save(&data).unwrap();
            let snap = activity::snapshot(&lib, &Idle, schema::now()).unwrap();
            assert!(!snap.items.iter().any(|item| item.id == ROW));
        }
        assert_eq!(
            COUNT_SCANS.with(std::cell::Cell::get),
            0,
            "dismissed notice never rescans"
        );
    }

    #[test]
    fn r62_notice_never_shown_without_older_recordings_and_omits_uncertain_count() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let lib = Library::open(tmp.path().join("library"))
            .unwrap()
            .with_cleanup_profile(&data);
        let mut config = Config::default();
        config.library = Some(lib.root().to_path_buf());
        config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        config.save(&data).unwrap();

        let (current, _) = make_meeting(&lib, "Current meeting", false);
        cleanup::reset_hash_reads();
        COUNT_SCANS.with(|count| count.set(0));
        LEDGER_READS.with(|count| count.set(0));
        MEETING_READS.with(|count| count.set(0));
        for _ in 0..3 {
            let snap = activity::snapshot(&lib, &Idle, schema::now()).unwrap();
            assert!(!snap.items.iter().any(|item| item.id == ROW));
        }
        assert_eq!(cleanup::hash_reads(), 0);
        assert_eq!(COUNT_SCANS.with(std::cell::Cell::get), 1);
        assert_eq!(LEDGER_READS.with(std::cell::Cell::get), 1);
        assert_eq!(MEETING_READS.with(std::cell::Cell::get), 0);

        // One older recording + one truncated/corrupt ledger -> exact count is uncertain, so omit number.
        let (_older, _) = make_meeting(&lib, "Legacy meeting", true);
        let corrupt_ledger = Store::library(lib.root()).file(&Owner::Meeting(current));
        fs::write(&corrupt_ledger, b"{").unwrap();

        let snap = activity::snapshot(&lib, &Idle, schema::now()).unwrap();
        let row = snap
            .items
            .iter()
            .find(|item| item.id == ROW)
            .expect("notice shown without number");
        assert_eq!(
            row.progress.words,
            "Your Storage rule applies to recordings made after you updated BroScribe. Older recordings stay on your disk; delete them yourself if you no longer need them."
        );
    }

    fn restore_meeting_without_ledger(lib: &Library, title: &str) -> (MeetingId, PathBuf) {
        let id = lib.new_meeting_id().unwrap();
        let meeting = sample_meeting(id.clone(), title);
        let dir = lib
            .root()
            .join("2024/03")
            .join(format!("2024-03-10-restored-{}", id.short_hex()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(crate::paths::MEETING_JSON),
            serde_json::to_vec_pretty(&meeting).unwrap(),
        )
        .unwrap();
        let audio = dir.join("audio.m4a");
        fs::write(&audio, vec![0x6Bu8; 4096]).unwrap();
        (id, audio)
    }

    #[test]
    fn r65_restored_pre_upgrade_meeting_without_ledger_gets_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let lib = Library::open(tmp.path().join("library"))
            .unwrap()
            .with_cleanup_profile(&data);
        let mut config = Config::default();
        config.library = Some(lib.root().to_path_buf());
        config.retention = Retention::DeleteAfterDays { days: 30 };
        config.save(&data).unwrap();

        let (_current, _) = make_meeting(&lib, "Current meeting", false);
        assert!(Store::library(lib.root()).dir.join(".migrated").is_file());

        // Nothing older yet.
        let snap = activity::snapshot(&lib, &Idle, schema::now()).unwrap();
        assert!(!snap.items.iter().any(|item| item.id == ROW));

        // Restore a pre-upgrade meeting folder with audio and no ledger into the migrated library.
        let (_restored, _) = restore_meeting_without_ledger(&lib, "Restored pre-upgrade");
        crate::library::reset_read_counters();
        let snap = activity::snapshot(&lib, &Idle, schema::now()).unwrap();
        assert_eq!(crate::library::transcript_reads(), (0, 0));
        let row = snap
            .items
            .iter()
            .find(|item| item.id == ROW)
            .expect("restored ledger-less pre-upgrade meeting triggers notice");
        assert_eq!(
            row.progress.words,
            "Your Storage rule applies to recordings made after you updated BroScribe. 1 older recording stays on your disk; delete it yourself if you no longer need it."
        );

        // Fresh profile with both a ledgered older recording and the restored ledger-less one sees 2.
        let (_ledgered_older, _) = make_meeting(&lib, "Ledgered legacy", true);
        let data_b = tmp.path().join("data-b");
        let mut config_b = Config::default();
        config_b.library = Some(lib.root().to_path_buf());
        config_b.retention = Retention::DeleteAfterDays { days: 30 };
        config_b.save(&data_b).unwrap();
        let lib_b = Library::open_existing(lib.root())
            .unwrap()
            .with_cleanup_profile(&data_b);
        let snap = activity::snapshot(&lib_b, &Idle, schema::now()).unwrap();
        let row = snap
            .items
            .iter()
            .find(|item| item.id == ROW)
            .expect("both ledgered and restored older recordings counted");
        assert_eq!(
            row.progress.words,
            "Your Storage rule applies to recordings made after you updated BroScribe. 2 older recordings stay on your disk; delete them yourself if you no longer need them."
        );
    }

    #[test]
    fn notice_counts_audio_restored_after_migration_missed_it() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let (id, audio) = restore_meeting_without_ledger(&lib, "Legacy meeting");
        let backup = tmp.path().join("backup.m4a");
        fs::rename(&audio, &backup).unwrap();
        lib.write(|_| Ok(())).unwrap();
        let store = Store::library(lib.root());
        let ledger = store.read(&Owner::Meeting(id)).unwrap().unwrap();
        assert!(ledger.migrated && !ledger.only_jobs());
        assert!(
            !ledger
                .entries
                .iter()
                .any(|entry| entry.kind == Kind::Recording)
        );
        assert_eq!(
            count_older_recordings(&lib).unwrap(),
            OlderCount::None { uncertain: false }
        );

        fs::rename(backup, audio).unwrap();
        cleanup::reset_hash_reads();
        assert_eq!(count_older_recordings(&lib).unwrap(), OlderCount::Exact(1));
        assert_eq!(cleanup::hash_reads(), 0);
    }

    #[test]
    fn r66_restored_audio_in_ledgered_folder_invalidates_empty_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let lib = Library::open(tmp.path().join("library"))
            .unwrap()
            .with_cleanup_profile(&data);
        let mut config = Config::default();
        config.library = Some(lib.root().into());
        config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        config.save(&data).unwrap();
        let (_, audio) = make_meeting(&lib, "Restored audio", true);
        let backup = tmp.path().join("backup.m4a");
        fs::rename(&audio, &backup).unwrap();
        crate::library::reset_read_counters();
        assert!(discover_notice(&lib, &config).unwrap().is_none());
        assert_eq!(crate::library::transcript_reads(), (0, 0));

        fs::rename(backup, audio).unwrap();
        assert_eq!(
            discover_notice(&lib, &config).unwrap().unwrap().count,
            Some(1)
        );
    }

    #[test]
    fn r65_clean_library_caches_zero_result_until_library_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let lib = Library::open(tmp.path().join("library"))
            .unwrap()
            .with_cleanup_profile(&data);
        let mut config = Config::default();
        config.library = Some(lib.root().to_path_buf());
        config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        config.save(&data).unwrap();

        for i in 0..10 {
            make_meeting(&lib, &format!("Current {i}"), false);
        }

        cleanup::reset_hash_reads();
        COUNT_SCANS.with(|count| count.set(0));
        LEDGER_READS.with(|count| count.set(0));
        MEETING_READS.with(|count| count.set(0));
        for _ in 0..5 {
            let snap = activity::snapshot(&lib, &Idle, schema::now()).unwrap();
            assert!(!snap.items.iter().any(|item| item.id == ROW));
        }
        assert_eq!(cleanup::hash_reads(), 0);
        assert_eq!(
            COUNT_SCANS.with(std::cell::Cell::get),
            1,
            "unchanged clean library must reuse cached zero result"
        );
        assert_eq!(LEDGER_READS.with(std::cell::Cell::get), 10);
        assert_eq!(MEETING_READS.with(std::cell::Cell::get), 0);

        // Restoring a pre-upgrade meeting invalidates the cached zero result.
        let (_restored, _) = restore_meeting_without_ledger(&lib, "Restored after cache");
        let snap = activity::snapshot(&lib, &Idle, schema::now()).unwrap();
        assert!(snap.items.iter().any(|item| item.id == ROW));
        assert_eq!(COUNT_SCANS.with(std::cell::Cell::get), 2);
    }

    #[cfg(unix)]
    #[test]
    fn r88_unreadable_dismissed_notice_receipt_is_not_replaced() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let lib = Library::open(tmp.path().join("library"))
            .unwrap()
            .with_cleanup_profile(&data);
        let mut config = Config::default();
        config.library = Some(lib.root().to_path_buf());
        config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        config.save(&data).unwrap();
        let (_older, _) = make_meeting(&lib, "Legacy meeting", true);

        use crate::queue::{IMPORT_KIND, Queue};

        let queue = Queue::open(lib.root()).unwrap();
        let job = lib
            .write(|tx| queue.enqueue(tx, IMPORT_KIND, "synthetic", serde_json::json!({})))
            .unwrap();
        let at = schema::now();
        let mut healthy = activity::snapshot(&lib, &Idle, at).unwrap().items;
        assert!(healthy.iter().any(|item| item.id == ROW));
        healthy.retain(|item| item.id != ROW);
        assert!(healthy.iter().any(|item| item.id == job.as_str()));
        dismiss_notice(&lib).unwrap();
        assert!(
            !activity::snapshot(&lib, &Idle, schema::now())
                .unwrap()
                .items
                .iter()
                .any(|item| item.id == ROW)
        );

        let receipt = activity::profile_activity_path(&lib, NOTICE_KIND).unwrap();
        let before = fs::read_to_string(&receipt).unwrap();
        fs::set_permissions(&receipt, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = fs::read(&receipt).is_err();
        let refresh = activity::snapshot(&lib, &Idle, at).unwrap();
        let direct = discover_notice(&lib, &config);
        fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();

        if !unreadable {
            // Root can read mode-000 files; nothing to assert for permission denial.
            return;
        }
        assert!(direct.is_err(), "unreadable receipt must propagate error");
        assert!(!refresh.items.iter().any(|item| item.id == ROW));
        assert_eq!(refresh.items, healthy);
        assert_eq!(fs::read_to_string(&receipt).unwrap(), before);
        assert!(
            !activity::snapshot(&lib, &Idle, schema::now())
                .unwrap()
                .items
                .iter()
                .any(|item| item.id == ROW)
        );
    }
}
