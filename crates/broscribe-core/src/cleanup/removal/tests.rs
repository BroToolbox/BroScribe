//! The one removal operation on synthetic files.

use super::*;
use crate::{Library, cleanup};

fn library() -> (tempfile::TempDir, Library) {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path().join("library")).unwrap();
    (tmp, lib)
}

fn target() -> Target {
    Target::Recording(MeetingId::parse("m-000001").unwrap())
}

#[test]
fn selected_visual_text_only_reaches_the_reserved_file() {
    let tmp = tempfile::tempdir().unwrap();
    let root = StoreRoot::open(tmp.path()).unwrap().unwrap();
    let dir = tmp.path().join("capture");
    fs::create_dir(&dir).unwrap();
    let path = dir.join(cleanup::VISUAL_CONTEXT);
    let moved = dir.join("moved");
    let text = br#"{"text":"synthetic title"}"#;
    let create = || {
        root.create_visual_file(&path, text, |identity, mark| {
            assert!(mark.matches_bytes(text));
            assert_eq!(root.regular_file_info(&path)?, Some((identity, 1)));
            assert_eq!(fs::read(&path).unwrap(), b"{");
            for folder in [tmp.path(), dir.as_path()] {
                for entry in fs::read_dir(folder).unwrap() {
                    let name = entry.unwrap().file_name();
                    let name = name.to_string_lossy();
                    assert!(!name.starts_with(".broscribe-copy-"));
                    assert!(crate::fsutil::atomic_temp_target(&name).is_none());
                }
            }
            // Even an identical placeholder at the same name must not receive text.
            fs::rename(&path, &moved).unwrap();
            fs::write(&path, b"{").unwrap();
            Ok(())
        })
    };
    assert!(create().is_err());
    assert_eq!(fs::read(&moved).unwrap(), b"{");
    assert_eq!(fs::read(&path).unwrap(), b"{");
    fs::remove_file(&path).unwrap();
    let mark = root.create_visual_file(&path, text, |_, _| Ok(())).unwrap();
    assert!(mark.matches_file(&path).unwrap());
    let old = FileIdentity::from_file(&fs::File::open(&moved).unwrap()).unwrap();
    assert!(root.sync_visual_file(&path, old).is_err());
    assert_eq!(fs::read(&path).unwrap(), text);
}

#[test]
fn prepared_file_refuses_a_write_between_publication_attempts() {
    let tmp = tempfile::tempdir().unwrap();
    let store = StoreRoot::open(tmp.path()).unwrap().unwrap();
    let occupied = tmp.path().join("occupied.wav");
    fs::write(&occupied, b"existing").unwrap();
    let mut prepared = store
        .prepare_verified_file(&occupied, |file| {
            file.write_all(b"original").unwrap();
            Ok(crate::ledger::bytes_mark(b"original"))
        })
        .unwrap();
    assert_eq!(prepared.publish(&store, &occupied).unwrap(), None);

    let scratch = prepared.scratch.as_ref().unwrap().path();
    fs::write(scratch, b"modified").unwrap();
    let free = tmp.path().join("free.wav");
    let error = prepared.publish(&store, &free).unwrap_err();
    assert!(error.to_string().contains("changed while copying"));
    assert!(!free.exists());
    assert_eq!(fs::read(occupied).unwrap(), b"existing");
}

#[test]
fn publish_in_read_failure_cleans_up_scratch_file() {
    let tmp = tempfile::tempdir().unwrap();
    let store = StoreRoot::open(tmp.path()).unwrap().unwrap();
    let dest = tmp.path().join("clip.wav");
    let mut prepared = store
        .prepare_verified_file(&dest, |file| {
            file.write_all(b"private-audio").unwrap();
            Ok(crate::ledger::bytes_mark(b"private-audio"))
        })
        .unwrap();
    // Replace the open scratch handle with a write-only handle to the exact same
    // file so directory stamp verification succeeds while `handle_mark` fails to read.
    let scratch_path = prepared.scratch.as_ref().unwrap().path().to_path_buf();
    let temp_path = prepared.scratch.take().unwrap().into_temp_path();
    let write_only = fs::OpenOptions::new()
        .write(true)
        .open(&scratch_path)
        .unwrap();
    prepared.scratch = Some(tempfile::NamedTempFile::from_parts(write_only, temp_path));

    let err = prepared.publish(&store, &dest).unwrap_err();
    assert!(matches!(err, Error::Io { .. }), "{err:?}");
    drop(prepared);
    assert!(!dest.exists());
    let leftovers: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert!(
        leftovers.is_empty(),
        "failed verification read must still delete scratch file on drop: {leftovers:?}"
    );
}

#[test]
#[cfg(unix)]
fn prepare_verified_file_handles_post_write_identity_change_and_cleans_up_on_error() {
    // Simulate filesystems (macOS exFAT/FAT32) that assign a new inode on first write:
    // replace the empty scratch entry with a fresh inode at the same name inside write_verified.
    let swap_scratch_inode = |folder: &Path, file: &mut fs::File, payload: &[u8]| {
        let scratch_path = fs::read_dir(folder)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(".broscribe-copy-"))
            })
            .expect("scratch entry");
        // Keep the old inode occupied briefly so the OS allocates a distinct inode.
        let _hold = fs::File::open(&scratch_path).unwrap();
        let placeholder = folder.join(".inode-hold");
        fs::write(&placeholder, b"x").unwrap();
        fs::remove_file(&scratch_path).unwrap();
        let mut fresh = fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&scratch_path)
            .unwrap();
        fresh.write_all(payload).unwrap();
        let _ = fs::remove_file(&placeholder);
        *file = fresh;
    };

    // 1. Success path: post-write identity matches the entry and publishes cleanly.
    let tmp = tempfile::tempdir().unwrap();
    let canon = tmp.path().canonicalize().unwrap();
    let dir = Dir::open(&canon).unwrap();
    let dest = canon.join("exfat-clip.wav");
    publish_verified_file(dir, &dest, |file| {
        swap_scratch_inode(&canon, file, b"exfat-audio");
        Ok(crate::ledger::bytes_mark(b"exfat-audio"))
    })
    .unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"exfat-audio");
    let leftovers: Vec<_> = fs::read_dir(&canon)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains("broscribe-copy"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "leftover scratch files: {leftovers:?}"
    );

    // 2. Error path after first write: cleanup reads the post-write identity and unlinks scratch.
    let tmp_err = tempfile::tempdir().unwrap();
    let canon_err = tmp_err.path().canonicalize().unwrap();
    let dir_err = Dir::open(&canon_err).unwrap();
    let dest_err = canon_err.join("exfat-fail.wav");
    let err = publish_verified_file(dir_err, &dest_err, |file| {
        swap_scratch_inode(&canon_err, file, b"partial-audio");
        Err(Error::Internal("simulated failure after write".into()))
    })
    .unwrap_err();
    assert!(err.to_string().contains("simulated failure"));
    let leftovers: Vec<_> = fs::read_dir(&canon_err)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert!(
        leftovers.is_empty(),
        "error cleanup must unlink scratch after post-write inode change: {leftovers:?}"
    );
}

#[test]
fn r65_interrupted_enrollment_copy_can_retry_at_the_same_name() {
    let (_tmp, lib) = library();
    let store = StoreRoot::open(lib.root()).unwrap().unwrap();
    let path = lib.root().join("enrollment/sample.wav");
    let bytes = b"complete synthetic sample";
    let failed = store.create_marked_file_with(&path, bytes, |file| {
        file.write_all(b"partial sample")?;
        Err(ErrorKind::StorageFull.into())
    });
    assert!(failed.is_err());
    assert!(!path.exists());
    assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 0);
    let mark = store.create_marked_file(&path, bytes).unwrap();
    assert_eq!(mark, crate::ledger::bytes_mark(bytes));
    assert!(matches!(
        store.create_marked_file(&path, b"other sample"),
        Err(Error::AlreadyExists(_))
    ));
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn r39_untouched_discard_dismissal_says_the_recording_is_saved_as_a_meeting() {
    assert_eq!(
        Target::Session("s-20261116-100000-abcd".into()).dismissal_consequence(false),
        Some("The recording will be kept and saved as a meeting.")
    );
}

#[test]
fn targets_round_trip_through_their_key() {
    for key in [
        "meeting:m-000001",
        "recording:m-000001",
        "session:s-20261116-100000-abcd",
        "person:p-a1a1a1",
        "voice:p-a1a1a1",
        "readings:p-a1a1a1",
    ] {
        assert_eq!(Target::parse(key).unwrap().key(), key);
    }
    for bad in ["meeting", "session:../x", "thing:m-000001", "person:Ana"] {
        assert!(Target::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn r52_cleanup_explains_unreadable_file_records() {
    let entry: PendingEntry = serde_json::from_value(serde_json::json!({
        "target": target(),
        "items": [{"path": "synthetic/file-records.json", "reason": Doubt::RestoreLedger}],
        "advice": MEETING_LEDGER_ADVICE,
        "at": crate::schema::now(),
    }))
    .unwrap();
    assert_eq!(
        entry.summary(),
        "1 item needs readable records of the files BroScribe created."
    );
    assert!(entry.details().contains(Doubt::RestoreLedger.words()));
    assert!(!entry.details().contains("ledger"));
}

/// The reasons read as plain words, grouped, without paths.
#[test]
fn a_pending_summary_is_plain_words_without_paths() {
    let mut entry = PendingEntry {
        target: target(),
        title: Some("Synthetic planning".into()),
        items: vec![
            PendingItem {
                path: "/x/a".into(),
                reason: Doubt::InUse,
            },
            PendingItem {
                path: "/x/b".into(),
                reason: Doubt::InUse,
            },
            PendingItem {
                path: "/x/c".into(),
                reason: Doubt::Unreadable,
            },
        ],
        advice: ADVICE.into(),
        at: crate::schema::now(),
        profile: None,
        origin_profile: None,
        dismissed_at: None,
        identity: Default::default(),
        capture_files: None,
        delete_now: false,
        untouched: false,
        preview_only: false,
    };
    assert_eq!(
        entry.summary(),
        "1 item couldn't be read; 2 may still be in use."
    );
    entry.set_advice_in(None);
    assert!(entry.details().contains("/x/c — couldn't be read"));
    assert!(entry.details().ends_with(ADVICE));
    let error = entry.error();
    assert_eq!(error.code(), PENDING);
    assert!(!error.to_string().contains("/x/"), "{error}");
    assert!(error.to_string().contains("Synthetic planning"));
}

/// A plan can only be carried out under the cleanup fence, from a decided
/// plan.
#[test]
fn a_removal_runs_only_under_the_fence() {
    let (_tmp, lib) = library();
    let error = lib
        .write(|tx| {
            // Decided under the fence, carried out after it was released.
            let planned = cleanup::fenced(tx.root(), || {
                cleanup::decide(|| Ok(Removal::new(target(), None, "x")))
            })?;
            remove(tx, planned, |_| Ok(()))
        })
        .unwrap_err();
    assert_eq!(error.code(), "internal");
}

#[test]
fn all_or_pending() {
    let cases = [
        (Doubt::Unreadable, ADVICE),
        (Doubt::Damaged, ADVICE),
        (Doubt::OwnerUnknown, ADVICE),
        (Doubt::NotRegular, ADVICE),
        (Doubt::OnlyCopy, ADVICE),
        (Doubt::Legacy, ADVICE),
        (Doubt::InUse, "Try again when it finishes."),
        (Doubt::RecordingInUse, "Try again when it finishes."),
        (
            Doubt::RestoreProfile,
            "Restore access to the person profile, then choose Try again.",
        ),
    ];
    for (reason, advice) in cases {
        let (tmp, lib) = library();
        let file = tmp.path().join("audio.wav");
        let folder = tmp.path().join("artifacts");
        let blocker = tmp.path().join("blocked");
        fs::write(&file, b"synthetic audio").unwrap();
        fs::create_dir(&folder).unwrap();
        fs::write(&blocker, b"synthetic blocker").unwrap();
        let recorded = std::cell::Cell::new(false);
        let attempt = || {
            lib.write(|tx| {
                cleanup::fenced(lib.root(), || {
                    let plan = cleanup::decide(|| {
                        let mut removal = Removal::new(target(), None, "record");
                        removal.file(&file);
                        removal.folder(&folder);
                        if blocker.exists() {
                            removal.doubt(&blocker, reason);
                        }
                        Ok(removal)
                    })?;
                    remove(tx, plan, |_| {
                        recorded.set(true);
                        Ok(())
                    })
                })
            })
            .unwrap()
        };
        let Some(entry) = attempt().pending().cloned() else {
            panic!("{reason:?}: removal should be pending");
        };
        assert!(entry.untouched);
        assert_eq!(
            entry.items,
            [PendingItem {
                path: blocker.clone(),
                reason
            }]
        );
        assert_eq!(entry.advice, advice);
        assert_eq!(
            pending_entries(lib.root()).unwrap(),
            std::slice::from_ref(&entry)
        );
        assert!(!recorded.get());
        assert!(file.is_file() && folder.is_dir());
        lib.write(|tx| dismiss(tx, &entry)).unwrap();
        assert!(pending_entries(lib.root()).unwrap().is_empty());
        assert!(file.is_file() && folder.is_dir() && blocker.is_file());
        assert!(attempt().pending().is_some());
        fs::rename(&blocker, tmp.path().join("resolved")).unwrap();
        assert_eq!(attempt(), Removed::Deleted { files: 2 });
        assert!(recorded.get());
        assert!(!file.exists() && !folder.exists());
        assert!(pending_entries(lib.root()).unwrap().is_empty());
    }
}

#[test]
fn a_mid_commit_unlink_failure_can_only_be_retried() {
    let (tmp, lib) = library();
    let first = tmp.path().join("first.wav");
    let second = tmp.path().join("second.wav");
    fs::write(&first, b"first").unwrap();
    fs::write(&second, b"second").unwrap();
    let removed = lib
        .write(|tx| {
            cleanup::fenced(lib.root(), || {
                let planned = cleanup::decide(|| {
                    let mut removal = Removal::new(target(), None, "record");
                    removal.file(&first);
                    removal.file(&second);
                    Ok(removal)
                })?;
                fs::remove_file(&second).unwrap();
                fs::create_dir(&second).unwrap();
                remove(tx, planned, |_| {
                    panic!("an incomplete removal cannot update its record")
                })
            })
        })
        .unwrap();
    let Removed::Pending { entry, files } = removed else {
        panic!("the second unlink should have failed");
    };
    assert_eq!(files, 1);
    assert!(!entry.untouched && !first.exists() && second.is_dir());
    assert_eq!(
        entry.items,
        [PendingItem {
            path: second,
            reason: Doubt::NotRemoved
        }]
    );
    let error = lib.write(|tx| dismiss(tx, &entry)).unwrap_err();
    assert_eq!(error.code(), "cleanup_cannot_dismiss");
    assert_eq!(pending_entries(lib.root()).unwrap(), [entry]);
}

#[test]
#[cfg(unix)]
fn r51_post_unlink_pending_writes_report_progress_failures() {
    use std::os::unix::fs::PermissionsExt as _;

    for finish in [false, true] {
        let (tmp, lib) = library();
        let audio = tmp.path().join("audio.wav");
        fs::write(&audio, b"synthetic audio").unwrap();
        let permissions = fs::metadata(lib.root()).unwrap().permissions();
        let mut stop = None;
        let result = lib.write(|tx| {
            cleanup::fenced(lib.root(), || {
                let planned = cleanup::decide(|| {
                    let mut removal = Removal::new(target(), None, tx.root());
                    removal.file(&audio);
                    Ok(removal)
                })?;
                let record = |_: &mut WriteTx<'_>| {
                    fs::set_permissions(lib.root(), fs::Permissions::from_mode(0o500)).unwrap();
                    if finish {
                        Ok(())
                    } else {
                        Err(Error::Internal("injected partial removal".into()))
                    }
                };
                remove_reporting_progress(tx, planned, record, Some(&mut stop))
            })
        });
        fs::set_permissions(lib.root(), permissions).unwrap();
        assert!(!audio.exists());
        let removed = result.unwrap();
        assert_eq!(removed.files(), 1);
        assert_eq!(removed.is_deleted(), finish);
        assert_eq!(stop.unwrap().code(), cleanup::RECOVERY_PROGRESS_UNWRITABLE);
        assert_eq!(pending_entries(lib.root()).unwrap().len(), 1);
    }
}

#[test]
fn mixed_cleanup_waits_before_listing_only_movable_items() {
    let (_tmp, lib) = library();
    for (held, wait) in [
        (Doubt::InUse, "Wait for the job to finish."),
        (Doubt::RecordingInUse, "Wait for the recording to finish."),
    ] {
        let job = lib.root().join("live-work");
        let cache = lib.root().join("unreadable-cache");
        let mut plan = Removal::new(target(), None, "record");
        plan.doubt(&job, held);
        plan.doubt(&cache, Doubt::Unreadable);
        // A lower-level inspection can report the same held path again.
        plan.doubt(&job, Doubt::Unreadable);
        let mut entry = plan.pending().unwrap();
        assert!(entry.message().contains(&format!("{wait} Move")));
        let details = entry.details();
        assert!(details.contains(cache.to_str().unwrap()), "{details}");
        assert!(!details.contains(job.to_str().unwrap()), "{details}");

        // Old entries may have saved the generic move-out instruction.
        entry.advice = ADVICE.into();
        let path = lib.root().join(PENDING_FILE);
        fs::write(&path, serde_json::to_vec(&[entry]).unwrap()).unwrap();
        assert_eq!(pending_entries(lib.root()).unwrap()[0].details(), details);
    }
}

#[test]
#[cfg(unix)]
fn recording_proof_accepts_a_linked_root_spelled_as_a_directory() {
    let (tmp, lib) = library();
    fs::write(lib.root().join("audio.wav"), b"owned").unwrap();
    let link = tmp.path().join("linked-library");
    std::os::unix::fs::symlink(lib.root(), &link).unwrap();
    let root = link.join(".");

    let mut plan = Removal::new(target(), None, "record");
    plan.file_in(&root, &root.join("audio.wav"));
    assert!(plan.is_proven());
    assert_eq!(plan.len(), 1);
}

#[test]
#[cfg(unix)]
fn r41_store_parents_are_rechecked_before_every_unlink() {
    for (add, directory) in [
        (Removal::file_in as fn(&mut Removal, &Path, &Path), false),
        (Removal::folder_in, true),
        (Removal::empty_folder_in, true),
    ] {
        let (tmp, lib) = library();
        let store = tmp.path().join("store");
        let parent = store.join("nested");
        fs::create_dir_all(&parent).unwrap();
        let listed = parent.join("entry");
        let outside = tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let mut unrelated = outside.join("entry");
        if directory {
            fs::create_dir(&listed).unwrap();
            fs::create_dir(&unrelated).unwrap();
            unrelated.push("sentinel");
        } else {
            fs::write(&listed, b"owned").unwrap();
        }
        fs::write(&unrelated, b"unrelated").unwrap();
        let removed = lib
            .write(|tx| {
                cleanup::fenced(lib.root(), || {
                    let planned = cleanup::decide(|| {
                        let mut removal = Removal::new(target(), None, "record");
                        add(&mut removal, &store, &listed);
                        assert!(removal.is_proven());
                        Ok(removal)
                    })?;
                    fs::rename(&parent, tmp.path().join("original")).unwrap();
                    std::os::unix::fs::symlink(&outside, &parent).unwrap();
                    remove(tx, planned, |_| panic!("the record must stay available"))
                })
            })
            .unwrap();
        let entry = removed.pending().unwrap();
        assert_eq!(entry.items[0].path, parent);
        assert_eq!(entry.items[0].reason, Doubt::NotRegular);
        assert_eq!(fs::read(unrelated).unwrap(), b"unrelated");
    }
}

#[test]
#[cfg(unix)]
fn r47_unlink_under_a_search_only_ancestor() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let ancestor = tmp.path().join("ancestor");
    let lib = Library::open(ancestor.join("library")).unwrap();
    let audio = lib.root().join("audio.wav");
    fs::write(&audio, b"owned").unwrap();
    // The test owns this ancestor. Remove owner read permission to exercise
    // the same search-only access a different owner grants with mode 0711.
    fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o111)).unwrap();
    let listed = fs::read_dir(&ancestor);
    let removed = lib.write(|tx| {
        cleanup::fenced(lib.root(), || {
            let plan = cleanup::decide(|| {
                let mut removal = Removal::new(target(), None, "record");
                removal.file_in(lib.root(), &audio);
                Ok(removal)
            })?;
            remove(tx, plan, |_| Ok(()))
        })
    });
    fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o700)).unwrap();
    // A privileged test process can still list it.
    if listed.is_ok() {
        return;
    }
    assert_eq!(listed.err().unwrap().kind(), ErrorKind::PermissionDenied);
    assert_eq!(removed.unwrap(), Removed::Deleted { files: 1 });
    assert!(!audio.exists());
}

#[test]
fn r43_folder_unlink_does_not_hash_its_files_again() {
    let (tmp, lib) = library();
    let dir = tmp.path().join("journal");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("chunk"), b"synthetic audio").unwrap();
    HASH_READS.with(|count| count.set(0));
    let removed = lib
        .write(|tx| {
            cleanup::fenced(lib.root(), || {
                let plan = cleanup::decide(|| {
                    let mut removal = Removal::new(target(), None, "record");
                    removal.folder(&dir);
                    Ok(removal)
                })?;
                remove(tx, plan, |_| Ok(()))
            })
        })
        .unwrap();
    assert_eq!(removed, Removed::Deleted { files: 1 });
    assert_eq!(HASH_READS.with(std::cell::Cell::get), 1);
}

#[test]
fn r43_folder_unlink_keeps_a_child_changed_after_snapshot() {
    let (tmp, lib) = library();
    let dir = tmp.path().join("journal");
    fs::create_dir(&dir).unwrap();
    let chunk = dir.join("chunk");
    fs::write(&chunk, b"synthetic audio").unwrap();
    let removed = lib
        .write(|tx| {
            cleanup::fenced(lib.root(), || {
                let plan = cleanup::decide(|| {
                    let mut removal = Removal::new(target(), None, "record");
                    removal.folder(&dir);
                    Ok(removal)
                })?;
                fs::write(&chunk, b"replacement audio").unwrap();
                remove(tx, plan, |_| panic!("changed child must keep the record"))
            })
        })
        .unwrap();
    assert!(removed.pending().is_some());
    assert_eq!(fs::read(chunk).unwrap(), b"replacement audio");
}

#[test]
#[cfg(unix)]
fn a_bound_child_does_not_follow_a_replaced_parent() {
    let (tmp, _) = library();
    let root = tmp.path().join("store");
    let job = root.join("job");
    let child = job.join("audio.wav");
    let other = tmp.path().join("outside");
    fs::create_dir_all(&job).unwrap();
    fs::create_dir(&other).unwrap();
    fs::write(&child, b"identical audio").unwrap();
    fs::write(other.join("audio.wav"), b"identical audio").unwrap();
    let store = StoreRoot::open(&root).unwrap().unwrap();
    let checked = store.check(&child, fs::Metadata::is_file).unwrap().unwrap();
    let parent = Dir::open(checked.parent().unwrap()).unwrap();
    let bound = Contents::read(&parent, &checked, false).unwrap();

    fs::rename(&job, root.join("original")).unwrap();
    std::os::unix::fs::symlink(&other, &job).unwrap();

    assert!(Dir::open(checked.parent().unwrap()).is_err());
    assert!(bound.remove(&parent, &checked, false).unwrap());
    assert_eq!(
        fs::read(other.join("audio.wav")).unwrap(),
        b"identical audio"
    );
}

/// A link is never followed and something that is no ordinary file is
/// never opened or removed: both are items of their own kind.
#[test]
#[cfg(unix)]
fn links_and_special_files_are_never_followed() {
    let (tmp, _lib) = library();
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("keep.wav"), b"x").unwrap();
    let link = tmp.path().join("link");
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    let fifo = tmp.path().join("pipe");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let mut removal = Removal::new(target(), None, "record");
    // A folder that is a link: not proven.
    removal.folder(&link);
    removal.entry(&fifo);
    let entry = removal.pending().unwrap();
    assert_eq!(
        entry
            .items
            .iter()
            .map(|i| (i.path.clone(), i.reason))
            .collect::<Vec<_>>(),
        [(link, Doubt::NotRegular), (fifo, Doubt::NotRegular)]
    );
    assert!(outside.join("keep.wav").exists());
}

/// Astra A 2: binding a file to its verified ledger mark ensures a replacement
/// before snapshotting OR after planning is never unlinked.
#[test]
fn r54_replacement_after_planning_and_mismatched_mark_stay() {
    let (_tmp, lib) = library();
    let root = lib.root();

    // Case 1: replacement between an earlier check and snapshotting (`marked_file_in`).
    let replaced_before = root.join("before.wav");
    fs::write(&replaced_before, b"original audio bytes").unwrap();
    let original_mark = crate::ledger::file_mark(&replaced_before).unwrap();
    fs::write(&replaced_before, b"user replacement bytes").unwrap();
    let mut removal = Removal::new(target(), None, root.join("record"));
    assert!(!removal.marked_file_in(root, &replaced_before, &original_mark));
    assert!(!removal.lists(&replaced_before));
    assert_eq!(removal.left(), [(replaced_before.clone(), Left::Changed)]);
    assert_eq!(
        fs::read(&replaced_before).unwrap(),
        b"user replacement bytes"
    );

    // Case 2: replacement after planning (between `decide` and `remove`).
    let replaced_after = root.join("after.wav");
    fs::write(&replaced_after, b"original planned bytes").unwrap();
    let mark = crate::ledger::file_mark(&replaced_after).unwrap();
    let outcome = lib
        .write(|tx| {
            let root = tx.root().to_owned();
            cleanup::fenced(&root, || {
                let planned = cleanup::decide(|| {
                    let mut removal = Removal::new(target(), None, root.join("record"));
                    assert!(removal.marked_file_in(&root, &replaced_after, &mark));
                    assert!(removal.lists(&replaced_after));
                    Ok(removal)
                })?;
                fs::write(&replaced_after, b"replaced after planning")
                    .map_err(|e| Error::io_at(&replaced_after, e))?;
                remove(tx, planned, |_| Ok(()))
            })
        })
        .unwrap();
    assert!(
        matches!(outcome, Removed::Pending { .. }),
        "replacement after planning must not be deleted: {outcome:?}"
    );
    assert_eq!(
        fs::read(&replaced_after).unwrap(),
        b"replaced after planning"
    );
}

/// A synthetic stopped journal with one marked chunk this version wrote.
fn r61_journal(root: &Path) -> PathBuf {
    let dir = root.join("s-20261206-100000-abcd");
    fs::create_dir_all(dir.join("mic")).unwrap();
    let chunk = dir.join("mic").join("000000.f32");
    fs::write(&chunk, [7u8; 16]).unwrap();
    let mark = crate::ledger::file_mark(&chunk).unwrap();
    let file_id = cleanup::file_identity(&fs::File::open(&chunk).unwrap()).unwrap();
    let manifest = serde_json::json!({
        "version": crate::lifecycle::SESSION_MANIFEST_VERSION,
        "session_id": "s-20261206-100000-abcd", "state": "stopped",
        "started_at": "2026-12-06T10:00:00Z",
        "mic": { "chunks": [{ "seq": 0, "owned": true, "mark": mark, "file_id": file_id }] },
    });
    fs::write(
        dir.join(crate::lifecycle::SESSION_MANIFEST),
        manifest.to_string(),
    )
    .unwrap();
    dir
}

fn r61_remove_capture(lib: &Library, root: &Path, dir: &Path) -> (bool, Vec<(PathBuf, Left)>) {
    lib.write(|tx| {
        cleanup::fenced(lib.root(), || {
            let mut removal = Removal::new(Target::Session("s".into()), None, dir);
            removal.capture_in(root, dir);
            let left = removal.left().to_vec();
            let mark = crate::ledger::capture_mark(dir).unwrap();
            removal.fence_capture(dir, Some(mark), None);
            let removed = removal.remove_saved_capture(tx)?;
            Ok((removed, left))
        })
    })
    .unwrap()
}

#[test]
fn r61_saved_capture_removal_never_takes_a_chunk_replaced_after_verification() {
    let (tmp, lib) = library();
    let root = tmp.path().join("journal");
    let dir = r61_journal(&root);
    let chunk = dir.join("mic").join("000000.f32");
    let replaced = chunk.clone();
    AFTER_CAPTURE_CHECK.with(|hook| {
        hook.replace(Some(Box::new(move || {
            fs::remove_file(&replaced).unwrap();
            fs::write(&replaced, b"restored audio").unwrap();
        })));
    });
    r61_remove_capture(&lib, &root, &dir);
    assert_eq!(fs::read(&chunk).unwrap(), b"restored audio");
}

#[test]
fn partial_capture_cleanup_keeps_a_same_byte_replacement() {
    let (tmp, lib) = library();
    let root = tmp.path().join("journal");
    let dir = r61_journal(&root);
    fs::write(dir.join("unlisted"), b"keep").unwrap();
    let chunk = dir.join("mic/000000.f32");
    let replaced = chunk.clone();
    let original = tmp.path().join("original");
    AFTER_CAPTURE_CHECK.with(|hook| {
        hook.replace(Some(Box::new(move || {
            fs::rename(&replaced, &original).unwrap();
            fs::copy(&original, &replaced).unwrap();
        })));
    });
    r61_remove_capture(&lib, &root, &dir);
    assert_eq!(fs::read(chunk).unwrap(), [7u8; 16]);
}

#[test]
fn r61_saved_capture_removal_takes_only_marked_chunks_this_version_wrote() {
    let (tmp, lib) = library();
    let root = tmp.path().join("journal");
    let dir = r61_journal(&root);
    // Listed as owned, but without the mark taken from its writer's handle.
    let manifest = dir.join(crate::lifecycle::SESSION_MANIFEST);
    let mut raw: serde_json::Value = crate::fsutil::read_json(&manifest).unwrap();
    raw["mic"]["chunks"][0]
        .as_object_mut()
        .unwrap()
        .remove("mark");
    fs::write(&manifest, raw.to_string()).unwrap();
    let chunk = dir.join("mic").join("000000.f32");
    r61_remove_capture(&lib, &root, &dir);
    assert_eq!(fs::read(&chunk).unwrap(), [7u8; 16]);
}

#[test]
fn r61_saved_capture_removal_still_removes_a_verified_journal() {
    let (tmp, lib) = library();
    let root = tmp.path().join("journal");
    let dir = r61_journal(&root);
    crate::cleanup::write_journal_metadata(
        &dir.join("title.json"),
        &crate::lifecycle::SessionTitle {
            title: "Synthetic title".into(),
            set_at: crate::schema::now(),
        },
    )
    .unwrap();
    r61_remove_capture(&lib, &root, &dir);
    assert!(!dir.exists());
}

#[test]
fn r62_journal_cleanup_without_a_manifest_removes_nothing() {
    let (tmp, lib) = library();
    let root = tmp.path().join("journal");
    let dir = r61_journal(&root);
    // The manifest disappears (a restore) after the ledger check; a file the
    // journal never listed sits beside the chunk.
    fs::remove_file(dir.join(crate::lifecycle::SESSION_MANIFEST)).unwrap();
    let unlisted = dir.join("mic").join("000001.f32");
    fs::write(&unlisted, b"restored audio").unwrap();
    lib.write(|tx| {
        cleanup::fenced(lib.root(), || {
            let mut removal = Removal::new(Target::Session("s".into()), None, &dir);
            removal.capture_in(&root, &dir);
            assert!(removal.planned_files().is_empty());
            assert!(!removal.lists(&dir));
            assert!(removal.left().contains(&(dir.clone(), Left::Changed)));
            assert!(!removal.remove_saved_capture(tx).unwrap());
            Ok(())
        })
    })
    .unwrap();
    assert_eq!(fs::read(&unlisted).unwrap(), b"restored audio");
    assert_eq!(
        fs::read(dir.join("mic").join("000000.f32")).unwrap(),
        [7u8; 16]
    );
}

#[test]
fn r62_resumed_discard_still_plans_its_bound_journal() {
    let (tmp, _lib) = library();
    let root = tmp.path().join("journal");
    let dir = r61_journal(&root);
    fs::remove_file(dir.join(crate::lifecycle::SESSION_MANIFEST)).unwrap();
    let mut removal = Removal::new(Target::Session("s".into()), None, &dir);
    removal.resumed_capture_in(&root, &dir);
    assert!(removal.lists(&dir));
}

#[test]
fn capture_walk_verifies_authenticated_wal_and_wal_only_chunks_and_leaves_foreign_wal() {
    let (tmp, lib) = library();
    let root = tmp.path().join("journal");
    let dir = r61_journal(&root);
    // Add segment 0 to manifest so WAL OpenChunk segment-ownership check passes.
    let manifest_path = dir.join(crate::lifecycle::SESSION_MANIFEST);
    let mut raw: serde_json::Value = crate::fsutil::read_json(&manifest_path).unwrap();
    raw["mic"]["segments"] = serde_json::json!([{ "index": 0 }]);
    let manifest_bytes = serde_json::to_vec(&raw).unwrap();
    fs::write(&manifest_path, &manifest_bytes).unwrap();
    let base_sha = crate::schema::sha256_hex(&manifest_bytes);

    // Create a second chunk listed ONLY in session.wal (not in session.json).
    let wal_chunk = dir.join("mic").join("000001.f32");
    fs::write(&wal_chunk, [9u8; 16]).unwrap();
    let wal_chunk_mark = crate::ledger::full_file_mark(&wal_chunk).unwrap();
    let wal_chunk_fid = cleanup::file_identity(&fs::File::open(&wal_chunk).unwrap()).unwrap();

    let header_json = serde_json::to_vec(&serde_json::json!({
        "op": "header",
        "session_id": "s-20261206-100000-abcd",
        "base_sha256": base_sha,
    }))
    .unwrap();
    let h0 = crate::lifecycle::wal_chain_hash(None, &header_json);
    let open_json = serde_json::to_vec(&serde_json::json!({
        "op": "open_chunk",
        "track": "mic",
        "entry": {
            "seq": 1,
            "segment": 0,
            "host_start_ns": 1_000_000_000u64,
            "frames": null,
            "owned": true,
            "file_id": wal_chunk_fid,
            "mark": null,
        }
    }))
    .unwrap();
    let h1 = crate::lifecycle::wal_chain_hash(Some(&h0), &open_json);
    let close_json = serde_json::to_vec(&serde_json::json!({
        "op": "close_chunk",
        "track": "mic",
        "seq": 1,
        "frames": 4,
        "mark": wal_chunk_mark,
        "checkpoint_mark": null,
    }))
    .unwrap();
    let h2 = crate::lifecycle::wal_chain_hash(Some(&h1), &close_json);

    let mut wal_bytes = Vec::new();
    for (hash, json) in [(&h0, &header_json), (&h1, &open_json), (&h2, &close_json)] {
        wal_bytes.extend_from_slice(hash.as_bytes());
        wal_bytes.push(b' ');
        wal_bytes.extend_from_slice(json);
        wal_bytes.push(b'\n');
    }
    fs::write(dir.join(crate::lifecycle::SESSION_WAL), &wal_bytes).unwrap();

    // CaptureWalk must verify BOTH session.wal and the WAL-only chunk 000001.f32,
    // cleanly removing the entire journal folder with nothing left unlisted.
    r61_remove_capture(&lib, &root, &dir);
    assert!(
        !dir.exists(),
        "verified session.wal and WAL-only chunks must be cleanly removed"
    );

    // Conversely, a foreign/unauthenticated session.wal must be left unlisted.
    let dir2 = r61_journal(&root);
    let foreign_wal = dir2.join(crate::lifecycle::SESSION_WAL);
    fs::write(&foreign_wal, b"not-a-valid-wal\n").unwrap();
    let mut removal = Removal::new(Target::Session("s".into()), None, &dir2);
    removal.capture_in(&root, &dir2);
    assert!(
        removal
            .left()
            .contains(&(foreign_wal.clone(), Left::Unlisted)),
        "foreign session.wal must stay unlisted: {:?}",
        removal.left()
    );

    // An authenticated WAL whose OpenChunk omits required `host_start_ns`
    // (which capture replay rejects) must also be rejected atomically without
    // authorizing removal of either session.wal or any WAL-listed chunk.
    let dir3 = r61_journal(&root);
    let m3_path = dir3.join(crate::lifecycle::SESSION_MANIFEST);
    let mut m3_raw: serde_json::Value = crate::fsutil::read_json(&m3_path).unwrap();
    m3_raw["mic"]["segments"] = serde_json::json!([{ "index": 0 }]);
    let m3_bytes = serde_json::to_vec(&m3_raw).unwrap();
    fs::write(&m3_path, &m3_bytes).unwrap();
    let bad_chunk = dir3.join("mic").join("000001.f32");
    fs::write(&bad_chunk, [5u8; 16]).unwrap();
    let bad_fid = cleanup::file_identity(&fs::File::open(&bad_chunk).unwrap()).unwrap();
    let h_bad0_json = serde_json::to_vec(&serde_json::json!({
        "op": "header",
        "session_id": "s-20261206-100000-abcd",
        "base_sha256": crate::schema::sha256_hex(&m3_bytes),
    }))
    .unwrap();
    let h_bad0 = crate::lifecycle::wal_chain_hash(None, &h_bad0_json);
    let bad_open_json = serde_json::to_vec(&serde_json::json!({
        "op": "open_chunk",
        "track": "mic",
        "entry": {
            "seq": 1,
            "segment": 0,
            "frames": null,
            "owned": true,
            "file_id": bad_fid,
            "mark": null,
        }
    }))
    .unwrap();
    let h_bad1 = crate::lifecycle::wal_chain_hash(Some(&h_bad0), &bad_open_json);
    let mut bad_wal = Vec::new();
    for (hash, json) in [(&h_bad0, &h_bad0_json), (&h_bad1, &bad_open_json)] {
        bad_wal.extend_from_slice(hash.as_bytes());
        bad_wal.push(b' ');
        bad_wal.extend_from_slice(json);
        bad_wal.push(b'\n');
    }
    let bad_wal_path = dir3.join(crate::lifecycle::SESSION_WAL);
    fs::write(&bad_wal_path, &bad_wal).unwrap();
    let mut removal3 = Removal::new(Target::Session("s".into()), None, &dir3);
    removal3.capture_in(&root, &dir3);
    assert!(
        removal3
            .left()
            .contains(&(bad_wal_path.clone(), Left::Unlisted)),
        "WAL with schema-invalid OpenChunk must stay unlisted: {:?}",
        removal3.left()
    );
    assert!(
        removal3
            .left()
            .contains(&(bad_chunk.clone(), Left::Unlisted)),
        "chunk from rejected WAL must stay unlisted: {:?}",
        removal3.left()
    );
}

mod hook_proptests {
    use super::*;

    #[derive(Clone, Copy, Debug)]
    enum AfterCheckFault {
        None,
        AddOutsideChunk,
        AddOutsideRootFile,
        ReplaceChunkUnlink,
        ReplaceChunkInPlace,
    }

    /// Property 1 & 3 under `AFTER_CAPTURE_CHECK`: any file added or replaced
    /// between capture verification and unlink is never deleted or overwritten;
    /// with no interference, the verified journal is completely removed.
    #[test]
    fn prop_after_capture_check_preserves_concurrent_outside_files() {
        let cases = [
            (AfterCheckFault::None, 16),
            (AfterCheckFault::AddOutsideChunk, 25),
            (AfterCheckFault::AddOutsideRootFile, 34),
            (AfterCheckFault::ReplaceChunkUnlink, 43),
            // Same-size (16-byte) in-place rewrite with different contents so a
            // check trusting unchanged file identity + length cannot slip past.
            (AfterCheckFault::ReplaceChunkInPlace, 16),
            (AfterCheckFault::ReplaceChunkInPlace, 52),
        ];
        for (fault, payload_len) in cases {
            let (tmp, lib) = library();
            let root = tmp.path().join("journal");
            let dir = r61_journal(&root);
            let payload: Vec<u8> = (0..payload_len)
                .map(|i| (i as u8).wrapping_mul(31).wrapping_add(7))
                .collect();
            assert_ne!(payload.as_slice(), &[7u8; 16][..]);
            let expected_path = match fault {
                AfterCheckFault::None => None,
                AfterCheckFault::AddOutsideChunk => Some(dir.join("mic").join("000001.f32")),
                AfterCheckFault::AddOutsideRootFile => Some(dir.join("outside-user.txt")),
                AfterCheckFault::ReplaceChunkUnlink | AfterCheckFault::ReplaceChunkInPlace => {
                    Some(dir.join("mic").join("000000.f32"))
                }
            };

            if let Some(target) = expected_path.clone() {
                let bytes = payload.clone();
                AFTER_CAPTURE_CHECK.with(|hook| {
                    hook.replace(Some(Box::new(move || {
                        if matches!(fault, AfterCheckFault::ReplaceChunkUnlink) {
                            let _ = fs::remove_file(&target);
                        }
                        fs::write(&target, &bytes).unwrap();
                    })));
                });
            }

            r61_remove_capture(&lib, &root, &dir);
            AFTER_CAPTURE_CHECK.with(|hook| {
                hook.replace(None);
            });

            match expected_path {
                None => {
                    assert!(
                        !dir.exists(),
                        "Property 3 violated: verified journal remained"
                    );
                }
                Some(path) => {
                    let actual = fs::read(&path).ok();
                    assert_eq!(
                        actual.as_deref(),
                        Some(payload.as_slice()),
                        "Property 1 violated under AFTER_CAPTURE_CHECK ({fault:?}): {path:?}",
                    );
                }
            }
        }
    }

    /// Property 1 under `BEFORE_UNLINK`: swapping the parent folder with a new folder
    /// or a symlink to an outside folder right before `unlinkat` never removes or
    /// modifies the replacement file at the original path.
    #[cfg(unix)]
    #[test]
    fn prop_before_unlink_never_deletes_swapped_parent_replacement() {
        for (idx, swap_with_symlink) in [false, true].into_iter().enumerate() {
            let payload_len = 24 + idx * 17;
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("current");
            let moved = tmp.path().join("moved");
            let outside_dir = tmp.path().join("outside");
            fs::create_dir(&path).unwrap();
            fs::write(path.join("audio"), b"planned original").unwrap();
            let path = path.canonicalize().unwrap();
            let file = path.join("audio");
            let parent = Dir::open(&path).unwrap();
            let snapshot = Contents::read(&parent, &file, false).unwrap();

            let replacement: Vec<u8> = (0..payload_len)
                .map(|i| (i as u8).wrapping_add(65))
                .collect();
            let orig_dir = path.clone();
            let moved_dir = moved.clone();
            let ext_dir = outside_dir.clone();
            let bytes = replacement.clone();
            BEFORE_UNLINK.with(|hook| {
                hook.replace(Some(Box::new(move || {
                    fs::rename(&orig_dir, &moved_dir).unwrap();
                    if swap_with_symlink {
                        fs::create_dir(&ext_dir).unwrap();
                        fs::write(ext_dir.join("audio"), &bytes).unwrap();
                        std::os::unix::fs::symlink(&ext_dir, &orig_dir).unwrap();
                    } else {
                        fs::create_dir(&orig_dir).unwrap();
                        fs::write(orig_dir.join("audio"), &bytes).unwrap();
                    }
                })));
            });

            let removed = snapshot.remove(&parent, &file, false).unwrap();
            BEFORE_UNLINK.with(|hook| {
                hook.replace(None);
            });

            assert!(removed);
            assert!(!moved.join("audio").exists());
            let actual = fs::read(path.join("audio")).ok();
            assert_eq!(
                actual.as_deref(),
                Some(replacement.as_slice()),
                "Property 1 violated under BEFORE_UNLINK (swap_with_symlink={swap_with_symlink})",
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn persisted_capture_removal_handles_shifted_st_dev_and_rejects_tampering() {
    use std::os::unix::fs::MetadataExt as _;

    let shift_file_id = |file_id: &str| {
        let (dev, ino) = file_id.split_once('-').unwrap();
        let shifted = u64::from_str_radix(dev, 16).unwrap() ^ 1;
        format!("{shifted:x}-{ino}")
    };
    let make_shifted_journal = |root: &Path| {
        let dir = root.join("s-20261225-100000-abcd");
        fs::create_dir_all(dir.join("mic")).unwrap();
        let chunk = dir.join("mic").join("000000.f32");
        let payload = [7u8; 16];
        fs::write(&chunk, payload).unwrap();
        let mark = crate::ledger::full_bytes_mark(&payload);
        let real_id = cleanup::file_identity(&fs::File::open(&chunk).unwrap()).unwrap();
        let shifted_id = shift_file_id(&real_id);
        let manifest = serde_json::json!({
            "version": crate::lifecycle::SESSION_MANIFEST_VERSION,
            "session_id": "s-20261225-100000-abcd",
            "state": "stopped",
            "started_at": "2026-12-25T10:00:00Z",
            "mic": { "chunks": [{ "seq": 0, "owned": true, "mark": mark, "file_id": shifted_id }] },
        });
        fs::write(
            dir.join(crate::lifecycle::SESSION_MANIFEST),
            manifest.to_string(),
        )
        .unwrap();
        (dir, chunk)
    };
    // 1. Shifted st_dev with exact st_ino and FullFile mark removes cleanly.
    let (tmp, lib) = library();
    let root = tmp.path().join("journal");
    let (dir, _chunk) = make_shifted_journal(&root);
    let (removed, left) = r61_remove_capture(&lib, &root, &dir);
    assert!(
        removed && left.is_empty(),
        "shifted st_dev should remove cleanly: removed={removed}, left={left:?}"
    );
    assert!(!dir.exists());

    // 2a. Replaced by a new file with identical bytes (new st_ino) stays Left::Changed.
    let (tmp, lib) = library();
    let root = tmp.path().join("journal");
    let (dir, chunk) = make_shifted_journal(&root);
    let old_hold = fs::File::open(&chunk).unwrap();
    let old_ino = old_hold.metadata().unwrap().ino();
    let replacement = dir.join("mic").join("replacement.tmp");
    fs::write(&replacement, [7u8; 16]).unwrap();
    fs::rename(&replacement, &chunk).unwrap();
    assert_ne!(fs::metadata(&chunk).unwrap().ino(), old_ino);
    drop(old_hold);
    let (_removed, left) = r61_remove_capture(&lib, &root, &dir);
    assert!(
        left.contains(&(chunk.clone(), Left::Changed)),
        "replaced inode with identical bytes must stay Left::Changed: {left:?}"
    );
    assert_eq!(fs::read(&chunk).unwrap(), [7u8; 16]);

    // 2b. Modified in place (O_TRUNC, same st_ino) stays Left::Changed.
    let (tmp, lib) = library();
    let root = tmp.path().join("journal");
    let (dir, chunk) = make_shifted_journal(&root);
    let orig_ino = fs::metadata(&chunk).unwrap().ino();
    {
        use std::io::Write as _;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&chunk)
            .unwrap();
        f.write_all(&[9u8; 16]).unwrap();
    }
    assert_eq!(fs::metadata(&chunk).unwrap().ino(), orig_ino);
    let (_removed, left) = r61_remove_capture(&lib, &root, &dir);
    assert!(
        left.contains(&(chunk.clone(), Left::Changed)),
        "in-place modified chunk must stay Left::Changed: {left:?}"
    );
    assert_eq!(fs::read(&chunk).unwrap(), [9u8; 16]);

    // 2c. Replaced by a symlink stays Left::Changed and leaves target untouched.
    let (tmp, lib) = library();
    let root = tmp.path().join("journal");
    let (dir, chunk) = make_shifted_journal(&root);
    let outside = tmp.path().join("outside.f32");
    fs::write(&outside, [7u8; 16]).unwrap();
    let outside_shifted =
        shift_file_id(&cleanup::file_identity(&fs::File::open(&outside).unwrap()).unwrap());
    let manifest_path = dir.join(crate::lifecycle::SESSION_MANIFEST);
    let mut raw: serde_json::Value = crate::fsutil::read_json(&manifest_path).unwrap();
    raw["mic"]["chunks"][0]["file_id"] = serde_json::json!(outside_shifted);
    fs::write(&manifest_path, raw.to_string()).unwrap();
    fs::remove_file(&chunk).unwrap();
    std::os::unix::fs::symlink(&outside, &chunk).unwrap();
    let (_removed, left) = r61_remove_capture(&lib, &root, &dir);
    assert!(
        left.contains(&(chunk.clone(), Left::Changed)),
        "symlinked chunk must stay Left::Changed: {left:?}"
    );
    assert!(
        fs::symlink_metadata(&chunk)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&outside).unwrap(), [7u8; 16]);
}

#[test]
#[cfg(unix)]
fn root_orphan_sweep_keeps_strict_recheck_and_refuses_swapped_root() {
    use std::time::{Duration, SystemTime};

    struct DeadProbe;
    impl crate::process::ProcessProbe for DeadProbe {
        fn is_alive(&self, _pid: u32) -> bool {
            false
        }
        fn current_pid(&self) -> u32 {
            4242
        }
    }

    let age = |path: &Path| {
        let old = SystemTime::now() - Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(old)
            .unwrap();
    };

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("library");
    let sub = root.join("sub");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&sub).unwrap();
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();

    let store = StoreRoot::open(&root).unwrap().unwrap();
    // Strict `recheck` and `contained_dirs` still refuse empty path and the root itself.
    assert!(store.recheck(&root, fs::Metadata::is_dir).is_err());
    assert!(store.recheck(Path::new(""), fs::Metadata::is_file).is_err());
    assert!(store.remove_regular_file(&root).is_err());
    assert_eq!(
        StoreRoot::contained_dirs(&root, vec![root.clone(), sub.clone(), root.join("linked")])
            .unwrap(),
        vec![sub.clone()]
    );
    assert_eq!(
        StoreRoot::contained_dirs_with_root(
            &root,
            vec![root.clone(), sub.clone(), root.join("linked")]
        )
        .unwrap(),
        vec![root.clone(), sub.clone()]
    );

    // Direct orphan in `root` is swept when `allow_root == true`, never when `false`.
    let orphan = root.join(".library.json.tmp-999-0000abcd");
    fs::write(&orphan, b"{").unwrap();
    age(&orphan);
    assert_eq!(
        store
            .sweep_orphan_temps_in(&root, false, &DeadProbe, Duration::from_secs(600))
            .unwrap(),
        0
    );
    assert!(orphan.exists());
    assert_eq!(
        store
            .sweep_orphan_temps_in(&root, true, &DeadProbe, Duration::from_secs(600))
            .unwrap(),
        1
    );
    assert!(!orphan.exists());

    // Swapping `root` with a symlink blocks root revalidation and preserves target orphans.
    let outside_orphan = outside.join(".library.json.tmp-999-0000abcd");
    fs::write(&outside_orphan, b"keep-symlink-target").unwrap();
    age(&outside_orphan);
    let moved = tmp.path().join("moved-original");
    fs::rename(&root, &moved).unwrap();
    std::os::unix::fs::symlink(&outside, &root).unwrap();
    assert!(store.recheck_dir(&root, true).is_err());
    assert_eq!(
        store
            .sweep_orphan_temps_in(&root, true, &DeadProbe, Duration::from_secs(600))
            .unwrap(),
        0
    );
    assert_eq!(fs::read(&outside_orphan).unwrap(), b"keep-symlink-target");

    // Swapping `root` with a brand-new real directory (different inode) also blocks revalidation.
    fs::remove_file(&root).unwrap();
    fs::create_dir(&root).unwrap();
    let swapped_dir_orphan = root.join(".library.json.tmp-999-0000abcd");
    fs::write(&swapped_dir_orphan, b"keep-new-dir").unwrap();
    age(&swapped_dir_orphan);
    assert!(store.recheck_dir(&root, true).is_err());
    assert_eq!(
        store
            .sweep_orphan_temps_in(&root, true, &DeadProbe, Duration::from_secs(600))
            .unwrap(),
        0
    );
    assert_eq!(fs::read(&swapped_dir_orphan).unwrap(), b"keep-new-dir");
}
