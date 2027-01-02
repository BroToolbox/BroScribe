//! Synthetic files only.

use super::*;

fn meeting(id: &str) -> Owner {
    Owner::Meeting(MeetingId::parse(id).unwrap())
}

/// Meeting `id`'s own folder below `root`.
fn folder(root: &Path, id: &str) -> PathBuf {
    root.join("2026/11")
        .join(format!("2026-11-02-1000-standup-{}", &id[2..]))
}

const JOB: &str = "j-0000000000000001";

/// A file's mark covers its length and its first and last MiB: a change
/// anywhere there, or in its length, no longer matches; the mark of a
/// large file reads only those parts.
#[test]
fn a_mark_tells_a_changed_file() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::library(tmp.path());
    fs::create_dir_all(folder(tmp.path(), "m-000001")).unwrap();
    for len in [16usize, 3 << 20] {
        let path = folder(tmp.path(), "m-000001").join(format!("f{len}"));
        let bytes: Vec<u8> = (0..len).map(|n| (n % 251) as u8).collect();
        fs::write(&path, &bytes).unwrap();
        store
            .record(&meeting("m-000001"), &path, Kind::Recording)
            .unwrap();
        let ledger = store.read(&meeting("m-000001")).unwrap().unwrap();
        let entry = ledger
            .entries
            .iter()
            .find(|e| store.resolve(e) == path)
            .unwrap();
        assert!(matches!(check(&store, entry), Check::Matches), "{len}");
        for edit in [0, len - 1] {
            let mut changed = bytes.clone();
            changed[edit] ^= 1;
            fs::write(&path, &changed).unwrap();
            assert!(
                matches!(check(&store, entry), Check::Changed),
                "{len} @ {edit}"
            );
        }
        fs::write(&path, [bytes.as_slice(), b"x"].concat()).unwrap();
        assert!(
            matches!(check(&store, entry), Check::Changed),
            "{len} longer"
        );
        fs::remove_file(&path).unwrap();
        assert!(matches!(check(&store, entry), Check::Missing), "{len}");
    }
}

/// A session's entries become its meeting's on publication; what it lists
/// later goes to the meeting too, and the meeting knows the session.
#[test]
fn adoption_moves_a_sessions_entries_to_its_meeting() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::library(tmp.path());
    let session = Owner::Session("s-20261116-100000-abcd".into());
    let queue = tmp.path().join(crate::paths::QUEUE_DIR);
    let (early, late) = (queue.join(JOB), queue.join("j-0000000000000002"));
    fs::create_dir_all(&early).unwrap();
    fs::create_dir_all(&late).unwrap();
    store.record(&session, &early, Kind::Job).unwrap();
    let id = MeetingId::parse("m-000001").unwrap();
    store.adopt("s-20261116-100000-abcd", &id).unwrap();
    store.record(&session, &late, Kind::Job).unwrap();
    let pointer = store.read(&session).unwrap().unwrap();
    assert_eq!(pointer.meeting.as_ref(), Some(&id));
    assert!(pointer.entries.is_empty());
    let owned = store.read(&Owner::Meeting(id)).unwrap().unwrap();
    let paths: Vec<_> = owned.entries.iter().map(|e| store.resolve(e)).collect();
    assert_eq!(paths, [early, late]);
    assert_eq!(owned.sessions, ["s-20261116-100000-abcd"]);
}

/// Profile stores keep each library's ledgers apart.
#[test]
fn profile_stores_are_per_library() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    let (one, two) = (tmp.path().join("one"), tmp.path().join("two"));
    for dir in [&one, &two] {
        fs::create_dir_all(dir).unwrap();
    }
    let file = cache.join("playback").join("x.wav");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, b"wav").unwrap();
    let (first, second) = (Store::cache(&cache, &one), Store::cache(&cache, &two));
    assert_ne!(
        first.file(&meeting("m-000001")),
        second.file(&meeting("m-000001"))
    );
    second
        .record(&meeting("m-000002"), &file, Kind::PlaybackCache)
        .unwrap();
    assert!(first.owners().unwrap().is_empty());
    assert!(first.reserved_paths().contains(&file));
    assert!(second.reserved_paths().contains(&file));
}

/// The owner a new job's folder is listed for comes from what the job is
/// for; imports and unknown kinds wait for their meeting.
#[test]
fn a_new_jobs_owner_comes_from_its_kind_and_key() {
    use crate::queue::*;
    let s = "s-20261116-100000-abcd";
    for (kind, key, owner) in [
        (
            RECORD_FINAL_KIND,
            s.to_owned(),
            Some(Owner::Session(s.into())),
        ),
        (
            RECORD_PROVISIONAL_KIND,
            format!("{s}@1"),
            Some(Owner::Session(s.into())),
        ),
        (ENRICH_KIND, "m-000001".into(), Some(meeting("m-000001"))),
        (
            TEMPLATE_KIND,
            "m-000001/notes".into(),
            Some(meeting("m-000001")),
        ),
        (
            TRANSLATE_KIND,
            "m-000001/pt-BR".into(),
            Some(meeting("m-000001")),
        ),
        (
            PLAYBACK_KIND,
            format!("m-000001/{}", "a".repeat(64)),
            Some(meeting("m-000001")),
        ),
        (IMPORT_KIND, "a".repeat(64), None),
        (MANIFEST_KIND, "source".into(), None),
        ("newer-kind", "m-000001".into(), None),
    ] {
        assert_eq!(owner_of_job(kind, &key), owner, "{kind}");
    }
}

/// Each kind of entry is valid only in its place for the ledger's owner:
/// the meeting's own folder (and only the records BroScribe rewrites
/// there), a queue job folder, a playback cache file, or the journal of one
/// of the ledger's own sessions. Anywhere else the ledger is damaged.
#[test]
fn r43_each_kind_lives_only_in_its_own_place() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("library");
    fs::create_dir_all(&root).unwrap();
    let library = Store::library(&root);
    let cache = Store::cache(&tmp.path().join("cache"), &root);
    let journal = Store::journal(&tmp.path().join("journal"), &root);
    let own = "2026/11/2026-11-02-1000-standup-00000a";
    let other = "2026/11/2026-11-02-1100-review-00000b";
    let (s, s2) = ("s-20261102-100000-abcd", "s-20261102-110000-ef01");
    let (only_s, only_s2) = ([s], [s2]);
    let quarantine = format!(".queue/{}", crate::queue::Queue::QUARANTINE_DIR);
    let (a, session) = (meeting("m-00000a"), Owner::Session(s.into()));
    let file = || Mark::File {
        len: 1,
        sha256: "0".repeat(64),
    };
    let capture = |id: &str| Mark::Capture {
        session: id.into(),
        started_at: "2026-11-02T10:00:00Z".into(),
        library: None,
    };
    let job = Mark::Job {
        id: JOB.into(),
        journal: None,
    };
    let accepted = |store: &Store, owner: &Owner, sessions: &[&str], entry: Entry| {
        let mut ledger = Ledger::new(owner.clone());
        ledger.sessions = sessions.iter().map(|s| s.to_string()).collect();
        let path = entry.path.clone();
        ledger.entries.push(entry);
        let file = store.file(owner);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, serde_json::to_vec(&ledger).unwrap()).unwrap();
        match store.read(owner) {
            Ok(Some(_)) => true,
            Err(Error::Schema(_)) => false,
            other => panic!("{}: {other:?}", path.display()),
        }
    };
    let entry = |path: &str, kind, mark| Entry::new(path.into(), kind, mark);

    let wrong_places = [
        "people/p-000001/person.md".to_owned(),
        "people/p-000001".into(),
        ".ledger/meeting-m-00000b.json".into(),
        format!("{other}/notes.md"),
        other.into(),
        "notes.md".into(),
        format!(".queue/{JOB}/audio.wav"),
        "2026/11".into(),
        "2026/11/notes.md".into(),
        "x/11/2026-11-02-1000-standup-00000a/audio.m4a".into(),
        ".profiles".into(),
        "ledger/0123456789abcdef/meeting-m-00000b.json".into(),
        format!("playback/{}.wav", "a".repeat(64)),
        s2.into(),
    ];
    // (store, owner, sessions, entry, accepted)
    let mut cases: Vec<(&Store, &Owner, &[&str], Entry, bool)> = Vec::new();
    for place in &wrong_places {
        for (kind, mark) in [
            (Kind::Folder, Mark::Folder),
            (Kind::Record, Mark::Rewritten),
            (Kind::Recording, file()),
            (Kind::Sidecar, file()),
            (Kind::Job, job.clone()),
        ] {
            cases.push((&library, &a, &[], entry(place, kind, mark), false));
        }
        if !place.starts_with("playback/") {
            let cached = entry(place, Kind::PlaybackCache, file());
            cases.push((&cache, &a, &[], cached, false));
        }
        if place != s2 {
            let journaled = entry(place, Kind::Journal, capture(s));
            cases.push((&journal, &session, &[], journaled, false));
        }
    }
    let wrong_for_kind = [
        (format!("{own}/sub"), Kind::Folder, Mark::Folder),
        (format!("{own}/meeting.json"), Kind::Folder, Mark::Folder),
        (own.into(), Kind::Record, Mark::Rewritten),
        (format!("{own}/notes.txt"), Kind::Record, Mark::Rewritten),
        (format!("{own}/audio.m4a"), Kind::Record, Mark::Rewritten),
        (
            format!("{own}/templates/x.txt"),
            Kind::Record,
            Mark::Rewritten,
        ),
        (own.into(), Kind::Recording, file()),
        (own.into(), Kind::Sidecar, file()),
        (".queue/j-0000000000000002".into(), Kind::Job, job.clone()),
        (format!("{quarantine}/{JOB}-soon"), Kind::Job, job.clone()),
        (format!("{own}/{JOB}"), Kind::Job, job.clone()),
    ];
    for (path, kind, mark) in wrong_for_kind {
        cases.push((&library, &a, &[], entry(&path, kind, mark), false));
    }
    let wav = format!("playback/{}.wav", "a".repeat(64));
    for (path, kind, mark) in [
        ("playback/sub/x.wav".to_owned(), Kind::PlaybackCache, file()),
        ("playback".into(), Kind::PlaybackCache, file()),
        (format!("{own}/audio.m4a"), Kind::Recording, file()),
        (own.into(), Kind::Folder, Mark::Folder),
    ] {
        cases.push((&cache, &a, &[], entry(&path, kind, mark), false));
    }
    for (owner, sessions, path, mark) in [
        (&session, &[][..], s2, capture(s)),
        (&session, &[], s2, capture(s2)),
        (&session, &[], ".discard", capture(s)),
        (&a, &[], s, capture(s)),
        (&a, &only_s2, s, capture(s)),
    ] {
        let journaled = entry(path, Kind::Journal, mark);
        cases.push((&journal, owner, sessions, journaled, false));
    }
    let nested = format!("{s}/sys");
    cases.push((
        &journal,
        &session,
        &[],
        entry(&nested, Kind::Journal, capture(s)),
        false,
    ));
    let owned_audio = format!("{own}/audio.m4a");
    for (store, owner, kind, mark) in [
        (&library, &session, Kind::Recording, file()),
        (&journal, &a, Kind::Recording, file()),
    ] {
        cases.push((store, owner, &[], entry(&owned_audio, kind, mark), false));
    }
    // The places that are right, so the table checks the rule, not a typo.
    for (path, kind, mark) in [
        (own.to_owned(), Kind::Folder, Mark::Folder),
        (format!("{own}/templates"), Kind::Folder, Mark::Folder),
        (format!("{own}/meeting.json"), Kind::Record, Mark::Rewritten),
        (format!("{own}/meeting.md"), Kind::Record, Mark::Rewritten),
        (
            format!("{own}/templates/notes.md"),
            Kind::Record,
            Mark::Rewritten,
        ),
        (owned_audio.clone(), Kind::Recording, file()),
        (format!("{own}/roster.json"), Kind::Sidecar, file()),
        (format!(".queue/{JOB}"), Kind::Job, job.clone()),
        (
            format!("{quarantine}/{JOB}-1764000000"),
            Kind::Job,
            job.clone(),
        ),
    ] {
        cases.push((&library, &a, &[], entry(&path, kind, mark), true));
    }
    let job_folder = format!(".queue/{JOB}");
    cases.push((
        &library,
        &session,
        &[],
        entry(&job_folder, Kind::Job, job.clone()),
        true,
    ));
    cases.push((
        &cache,
        &a,
        &[],
        entry(&wav, Kind::PlaybackCache, file()),
        true,
    ));
    let own_journal = entry(s, Kind::Journal, capture(s));
    cases.push((&journal, &session, &[], own_journal.clone(), true));
    cases.push((&journal, &a, &only_s, own_journal, true));

    let failures: Vec<_> = cases
        .into_iter()
        .filter_map(|(store, owner, sessions, entry, expected)| {
            let what = format!("{owner} {:?} at {}", entry.kind, entry.path.display());
            (accepted(store, owner, sessions, entry) != expected)
                .then(|| format!("{what}: expected accepted={expected}"))
        })
        .collect();
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A journal folder whose session record is gone is no proof of the
/// capture: it never matches, so its removal leaves it in place.
#[test]
fn r43_a_journal_folder_without_its_session_record_never_matches() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::journal(&tmp.path().join("journal"), tmp.path());
    let session = "s-20261102-100000-abcd";
    let dir = store.base().join(session);
    fs::create_dir_all(dir.join("sys")).unwrap();
    let entry = Entry {
        path: session.into(),
        kind: Kind::Journal,
        mark: Mark::Capture {
            session: session.into(),
            started_at: "2026-11-02T10:00:00Z".into(),
            library: None,
        },
        recording_sha256: None,
        file_id: None,
        visual_lifetime: None,
        visual_approval: None,
        visual_expired: None,
        legacy: Some(false),
    };
    assert!(matches!(check(&store, &entry), Check::Changed));
    let manifest = serde_json::json!({
        "version": crate::lifecycle::SESSION_MANIFEST_VERSION,
        "session_id": session,
        "started_at": "2026-11-02T10:00:00Z",
    });
    fs::write(
        dir.join(crate::lifecycle::SESSION_MANIFEST),
        manifest.to_string(),
    )
    .unwrap();
    assert!(matches!(check(&store, &entry), Check::Matches));
}

#[test]
fn file_mark_builder_matches_bytes_mark() {
    let span = MARK_SPAN as usize;
    let lengths = [
        0,
        1,
        17,
        span - 1,
        span,
        span + 1,
        2 * span - 1,
        2 * span,
        2 * span + 1,
        3 * span + 137,
    ];
    let chunk_sizes = [1, 7, 1024, span - 13, span, span + 19, 3 * span];
    for len in lengths {
        let data: Vec<u8> = (0..len)
            .map(|i| (i.wrapping_mul(31).wrapping_add(7)) as u8)
            .collect();
        let expected = bytes_mark(&data);
        for chunk in chunk_sizes {
            let mut builder = FileMarkBuilder::new();
            for part in data.chunks(chunk) {
                builder.update(part);
            }
            assert_eq!(
                builder.finish(),
                expected,
                "mismatch for len={len} chunk={chunk}"
            );
        }
    }
}

#[test]
fn opened_file_mark_matches_bytes_mark_and_rejects_short_read() {
    use std::io::Seek as _;

    let tmp = tempfile::tempdir().unwrap();
    let span = MARK_SPAN as usize;
    for len in [
        0,
        1,
        span - 1,
        span,
        span + 1,
        2 * span - 1,
        2 * span,
        2 * span + 1,
        3 * span + 137,
    ] {
        let data: Vec<u8> = (0..len)
            .map(|i| (i.wrapping_mul(31).wrapping_add(7)) as u8)
            .collect();
        let path = tmp.path().join(format!("sample-{len}.bin"));
        fs::write(&path, &data).unwrap();
        let mut file = fs::File::open(&path).unwrap();
        assert_eq!(
            opened_file_mark(&path, &mut file).unwrap(),
            bytes_mark(&data),
            "opened_file_mark mismatch for len={len}"
        );
    }

    // A short read (fewer bytes readable than metadata len) must error rather
    // than silently hashing a truncated sample under the original length.
    let path = tmp.path().join("short.bin");
    fs::write(&path, b"synthetic-bytes").unwrap();
    let mut file = fs::File::open(&path).unwrap();
    file.seek(std::io::SeekFrom::Start(4)).unwrap();
    let err = opened_file_mark(&path, &mut file).unwrap_err();
    assert_eq!(err.code(), "io");
}

#[test]
fn rollback_verified_append_truncates_only_exact_prefix_and_written_suffix() {
    use std::io::{Seek as _, SeekFrom, Write as _};

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("captions.jsonl");
    let prefix = b"{\"line\":1}\n";
    let appended = b"{\"line\":2}\n";
    fs::write(&path, prefix).unwrap();
    let Mark::FullFile {
        len: old_len,
        sha256: prev_sha,
    } = full_file_mark(&path).unwrap()
    else {
        panic!("expected FullFile mark");
    };

    // Exact prefix + exact suffix -> truncated cleanly back to prefix.
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    let (written, res) = write_all_counting(&mut file, appended);
    res.unwrap();
    assert_eq!(written, appended.len());
    assert!(rollback_verified_append(
        &mut file, old_len, &prev_sha, appended, written
    ));
    assert_eq!(fs::read(&path).unwrap(), prefix);

    // Foreign extra bytes appended -> refused, nothing truncated.
    file.seek(SeekFrom::End(0)).unwrap();
    file.write_all(appended).unwrap();
    file.write_all(b"{\"foreign\":true}\n").unwrap();
    assert!(!rollback_verified_append(
        &mut file,
        old_len,
        &prev_sha,
        appended,
        appended.len()
    ));
    assert!(fs::read(&path).unwrap().ends_with(b"{\"foreign\":true}\n"));

    // Foreign bytes of the same length as `appended` -> refused, nothing truncated.
    let foreign_same_len = b"{\"line\":9}\n";
    assert_eq!(foreign_same_len.len(), appended.len());
    let mut combined = prefix.to_vec();
    combined.extend_from_slice(foreign_same_len);
    fs::write(&path, &combined).unwrap();
    assert!(!rollback_verified_append(
        &mut file,
        old_len,
        &prev_sha,
        appended,
        appended.len()
    ));
    assert_eq!(fs::read(&path).unwrap(), combined);
}

#[cfg(unix)]
#[test]
fn unix_append_mode_preserves_concurrent_sentinel_and_refuses_length_drift() {
    use std::io::Write as _;

    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("captions.jsonl");
    let prefix = b"{\"line\":1}\n";
    let sentinel = b"{\"sentinel\":true}\n";
    let appended = b"{\"line\":2,\"longer_than_sentinel\":true}\n";

    // Test both FullFile and legacy sampled File marks.
    for use_full in [true, false] {
        fs::write(&path, prefix).unwrap();
        let prev = if use_full {
            full_file_mark(&path).unwrap()
        } else {
            file_mark(&path).unwrap()
        };
        let mut file = crate::fsutil::open_options_append_rollback()
            .open(&path)
            .unwrap();
        let hook_path = path.clone();
        on_next_append_after_seek(Some(Box::new(move || {
            let mut other = fs::OpenOptions::new()
                .append(true)
                .open(&hook_path)
                .unwrap();
            other.write_all(sentinel).unwrap();
        })));
        let res = verify_and_append_full_mark(&path, &mut file, &prev, appended).unwrap();
        assert!(
            res.is_none(),
            "concurrent append after seek must refuse publication (use_full={use_full})"
        );
        let on_disk = fs::read(&path).unwrap();
        let mut expected = prefix.to_vec();
        expected.extend_from_slice(sentinel);
        expected.extend_from_slice(appended);
        assert_eq!(
            on_disk, expected,
            "O_APPEND must preserve concurrent sentinel without overwriting it"
        );
    }
}
