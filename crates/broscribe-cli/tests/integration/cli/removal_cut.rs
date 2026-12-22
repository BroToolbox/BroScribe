use super::*;

#[test]
#[cfg(unix)]
fn r88_recording_confirmation_stays_in_the_backup_library() {
    use std::process::Command;

    let f = Fixture::new();
    let run_args = |args: &[&str]| {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            std::iter::once("broscribe")
                .chain(args.iter().copied())
                .map(OsString::from)
                .collect(),
            &f.deps,
            &mut out,
            &mut err,
        );
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    };
    let pasted_args = |line: &str| {
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!(r#"broscribe() {{ printf '%s\0' "$@"; }}; {line}"#))
            .output()
            .unwrap();
        assert!(output.status.success(), "{line}");
        String::from_utf8(output.stdout).unwrap()
    };
    let live = resolve_paths(f.deps.paths.as_ref())
        .unwrap()
        .default_library_dir;
    let backup = f.tmp.path().join("backup's library");
    let (code, imported, err) = run_args(&[
        "--json",
        "import",
        f.wav("synthetic.wav").to_str().unwrap(),
        "--handling",
        "copy",
    ]);
    assert_eq!(code, 0, "{imported}{err}");
    let imported: Value = serde_json::from_str(&imported).unwrap();
    let id = MeetingId::parse(imported["meeting_id"].as_str().unwrap()).unwrap();
    let id_str = id.as_str();
    assert!(
        Command::new("cp")
            .arg("-R")
            .arg(&live)
            .arg(&backup)
            .status()
            .unwrap()
            .success()
    );
    let lib = Library::open_existing(&live).unwrap();
    let live_wav = lib
        .meeting_audio_path(&lib.load_meeting(&id).unwrap())
        .unwrap()
        .unwrap();
    let backup_wav = backup.join(live_wav.strip_prefix(&live).unwrap());
    let preview = |selector: &[&str]| {
        let mut args = selector.to_vec();
        args.extend(["retention", "delete-now", id_str, "--dry-run"]);
        let (code, out, err) = run_args(&args);
        assert_eq!(code, 0, "{out}{err}");
        out
    };
    let selector = ["--library", backup.to_str().unwrap()];
    let canonical_backup =
        broscribe_platform::plain_verbatim(&broscribe_platform::stable_path(&backup));
    let canonical_selector = ["--library", canonical_backup.to_str().unwrap()];
    let confirm_line = |out: &str| {
        out.lines()
            .map(str::trim)
            .find(|line| line.starts_with("broscribe ") && line.contains("--expected-recording"))
            .unwrap()
            .to_owned()
    };
    let backup_preview = preview(&selector);
    let pasted = pasted_args(&confirm_line(&backup_preview));
    let args: Vec<_> = pasted.split_terminator('\0').collect();
    let without_selector = if args.starts_with(&canonical_selector) {
        &args[2..]
    } else {
        &args
    };
    let (code, out, err) = run_args(without_selector);
    assert_ne!(code, 0, "{out}{err}");
    assert!(err.contains("different library"), "{err}");
    assert!(live_wav.is_file() && backup_wav.is_file());

    assert!(args.starts_with(&canonical_selector), "{backup_preview}");
    let (code, out, err) = run_args(&args);
    assert_eq!(code, 0, "{out}{err}");
    assert!(live_wav.is_file() && !backup_wav.exists());

    let default_preview = preview(&[]);
    let pasted = pasted_args(&confirm_line(&default_preview));
    let default_args: Vec<_> = pasted.split_terminator('\0').collect();
    assert_eq!(
        default_args.first(),
        Some(&"retention"),
        "{default_preview}"
    );
    let (code, out, err) = run_args(&default_args);
    assert_eq!(code, 0, "{out}{err}");
    assert!(!live_wav.exists());
}

#[test]
fn r56_old_meeting_refusals_can_be_retried_or_dismissed_in_activity() {
    check_repaired_meeting_preview(true);
}

#[test]
fn r58_recording_refusal_preserves_unverified_files() {
    use broscribe_core::ledger::{Owner, Store};

    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let ledger = Store::library(lib.root()).file(&Owner::Meeting(id.clone()));
    std::fs::write(ledger, b"{ damaged").unwrap();
    let args = [
        "retention",
        "delete-now",
        id.as_str(),
        "--dry-run",
        "--record-refusal",
    ];
    let (_, terminal, _) = f.run(&args);
    let feed = f.json(&["activity"]);
    let row = feed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == format!("cleanup-recording:{id}"))
        .unwrap();
    let advice = broscribe_core::cleanup::LEGACY_RECORDING_LEDGER_ADVICE;
    let activity_words = row["progress"]["words"].as_str().unwrap();
    for words in [&terminal, activity_words] {
        assert!(words.contains(advice), "{words}");
        assert!(
            !words.contains("Deleting the whole meeting folder"),
            "{words}"
        );
    }
}

#[test]
fn r56_copy_details_lists_reference_and_copy_import_originals() {
    for handling in ["reference", "copy"] {
        let f = Fixture::new();
        let original = f.wav("synthetic-original.wav");
        let imported = f.json(&["import", original.to_str().unwrap(), "--handling", handling]);
        let id = imported["meeting_id"].as_str().unwrap();
        let preview = f.json(&["delete", id, "--dry-run"]);
        let token = preview["preview_confirmation"].as_str().unwrap();
        let deleted = f.json(&["delete", id, "--yes", "--expect-preview", token]);
        for report in [preview, deleted] {
            let details = report["left_in_place_details"]
                .as_str()
                .unwrap_or_else(|| panic!("{report}"));
            assert!(details.contains(original.to_str().unwrap()), "{details}");
            assert!(details.contains("original"), "{details}");
        }
        assert!(original.is_file());
    }
}

#[test]
fn r55_repaired_meeting_preview_clears_the_refusal_without_deleting() {
    check_repaired_meeting_preview(false);
}

fn check_repaired_meeting_preview(old: bool) {
    use broscribe_core::{
        cleanup::PENDING_FILE,
        ledger::{Owner, Store},
    };

    for action in ["retry", "new preview", "dismiss"] {
        let f = Fixture::new();
        let id = copied_meeting(&f);
        let lib = f.library();
        let ledger = Store::library(lib.root()).file(&Owner::Meeting(id.clone()));
        let backup = std::fs::read(&ledger).unwrap();
        std::fs::write(&ledger, b"{ damaged").unwrap();
        let preview = ["delete", id.as_str(), "--dry-run", "--record-refusal"];
        let refused = f.json(&preview);
        assert_eq!(refused["pending"]["preview_only"], true, "{refused}");
        if old {
            let file = lib.root().join(PENDING_FILE);
            let mut list: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            list[0]
                .as_object_mut()
                .unwrap()
                .remove("preview_only")
                .unwrap();
            std::fs::write(file, list.to_string()).unwrap();
        }
        let target = format!("meeting:{id}");
        if action == "dismiss" {
            let feed = f.json(&["activity"]);
            let row = feed["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == format!("cleanup-{target}"))
                .unwrap();
            let actions = row["actions"].as_array().unwrap();
            assert!(actions.iter().any(|a| a["verb"] == "cancel"), "{row}");
            let reply = f.json(&["cleanup", "dismiss", &target]);
            assert_eq!(reply["state"], "dismissed", "{reply}");
        } else {
            std::fs::write(&ledger, backup).unwrap();
            let dry_run = f.json(&["delete", id.as_str(), "--dry-run"]);
            assert!(dry_run["preview_confirmation"].is_string(), "{dry_run}");
            assert_eq!(
                f.json(&["cleanup", "list"])["pending"][0]["preview_only"].as_bool(),
                (!old).then_some(true)
            );
            let report = if action == "retry" {
                f.json(&["cleanup", "retry", &target])["meeting_preview"].clone()
            } else {
                f.json(&preview)
            };
            assert!(report["preview_confirmation"].is_string(), "{report}");
        }
        // Cancel by leaving the fresh preview without confirming.
        assert_eq!(
            f.json(&["cleanup", "list"])["pending"],
            serde_json::json!([]),
            "{action}"
        );
        assert!(lib.meeting_exists(&id).unwrap(), "{action}");
    }
}

#[test]
fn r51_activity_retry_of_refused_meeting_preview_requires_confirmation() {
    use broscribe_core::ledger::{Owner, Store};

    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let dir = lib.meeting_dir(&id).unwrap();
    let ledger = Store::library(lib.root()).file(&Owner::Meeting(id.clone()));
    let backup = std::fs::read(&ledger).unwrap();
    std::fs::write(&ledger, b"{ damaged").unwrap();
    let refused = f.json(&["delete", id.as_str(), "--dry-run", "--record-refusal"]);
    assert_eq!(refused["state"], "cleanup_pending");

    // Cancel by leaving the dialog without sending a confirmation.
    std::fs::write(ledger, backup).unwrap();
    let feed = f.json(&["activity"]);
    let retry = feed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == format!("cleanup-meeting:{id}"))
        .unwrap()["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|action| action["verb"] == "retry")
        .unwrap()["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect::<Vec<_>>();
    let reviewed = f.json(&retry);
    assert!(dir.is_dir(), "{reviewed}");
    let token = reviewed["meeting_preview"]["preview_confirmation"]
        .as_str()
        .unwrap();
    let deleted = f.json(&["delete", id.as_str(), "--yes", "--expect-preview", token]);
    assert_eq!(deleted["state"], "deleted", "{deleted}");
    assert!(!dir.exists());
}

#[test]
fn r31_dismiss_reports_only_storage_rule_requests_as_recurring() {
    use broscribe_core::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};

    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library().with_cleanup_profile(&f.data_dir());
    let target = Target::Recording(id.clone());
    for (delete_now, preview_only, storage_rule) in [
        (false, false, true),
        (true, false, false),
        (false, true, false),
    ] {
        let entry = PendingEntry {
            target: target.clone(),
            title: Some("Synthetic recording".into()),
            items: vec![PendingItem {
                path: lib.root().join("synthetic"),
                reason: Doubt::Unreadable,
            }],
            advice: cleanup::ADVICE.into(),
            at: broscribe_core::schema::now(),
            profile: None,
            origin_profile: None,
            dismissed_at: None,
            identity: Default::default(),
            capture_files: None,
            delete_now,
            untouched: true,
            preview_only,
        };
        lib.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
        let reply = f.json(&["cleanup", "dismiss", &target.key()]);
        assert_eq!(reply["storage_rule"], storage_rule, "{reply}");
        assert!(lib.meeting_exists(&id).unwrap());
    }
}

fn assert_meeting_record_needed(report: &Value, dir: &Path) {
    let pending = &report["pending"];
    assert_eq!(
        pending["items"],
        serde_json::json!([{"path": dir, "reason": "restore_meeting"}]),
        "{report}"
    );
    assert_eq!(
        pending["advice"],
        "Restore the listed meeting records from a backup or make them readable, then choose Try again."
    );
}

#[test]
fn r28_why_forget_requires_recovery_before_tombstone() {
    use broscribe_core::{ops, schema::Person};

    let f = Fixture::new();
    copied_meeting(&f);
    let lib = f.library();
    let person = lib.new_person_id();
    lib.write(|tx| tx.save_person(&Person::new(person.clone(), "Fixture Person")))
        .unwrap();
    std::fs::create_dir_all(lib.root().join(ops::FORGOTTEN_DIR)).unwrap();
    assert!(
        ops::forgotten_since(&lib, person.as_str())
            .unwrap()
            .is_none()
    );

    chmod(lib.root(), 0o555);
    let (code, out, err) = f.run(&["--json", "people", "forget", person.as_str(), "--yes"]);
    chmod(lib.root(), 0o755);

    assert_ne!(code, 0, "{out} {err}");
    assert!(out.contains("cleanup_recovery_unwritable"), "{out} {err}");
    assert!(
        ops::forgotten_since(&lib, person.as_str())
            .unwrap()
            .is_none()
    );
    assert!(lib.load_person(&person).is_ok());
    assert_eq!(
        f.json(&["cleanup", "list"])["pending"],
        serde_json::json!([])
    );
}

#[test]
fn r28_why_ready_meeting_preview_preserves_interruption() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (_, audio) = finished_job_with_copy(&f, &id);
    let dir = f.library().meeting_dir(&id).unwrap();
    chmod(&dir, 0o555);
    let initial = f.json(&["delete", id.as_str(), "--yes"]);
    chmod(&dir, 0o755);
    assert_eq!(initial["pending"]["untouched"], false, "{initial}");
    assert!(!audio.exists());

    let ready = f.json(&["delete", id.as_str(), "--dry-run", "--record-refusal"]);
    assert_eq!(ready["state"], "planned", "{ready}");
    assert_eq!(ready["deletion_started"], true, "{ready}");
    let (code, words, err) = f.run(&["delete", id.as_str(), "--dry-run"]);
    assert_eq!(code, 0, "{words} {err}");
    assert!(words.contains("The meeting isn’t fully deleted"), "{words}");
    assert!(!words.contains("Nothing was deleted"), "{words}");
}

#[test]
fn r31_foreign_meeting_preview_dismisses_without_deletion() {
    let mut f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let (job, _) = finished_job_with_copy(&f, &id);
    let job_dir = Queue::open(lib.root()).unwrap().job_dir(&job);
    chmod(&job_dir, 0);
    let blocked = f.json(&["delete", id.as_str(), "--yes"]);
    chmod(&job_dir, 0o700);
    assert_eq!(blocked["state"], "cleanup_pending", "{blocked}");

    f.deps.paths = Box::new(FakePaths::new(f.tmp.path().join("other-profile")));
    let preview = f.json(&["delete", id.as_str(), "--dry-run"]);
    assert_eq!(preview["state"], "cleanup_pending", "{preview}");
    let details = preview["pending_details"].as_str().unwrap();
    assert!(
        details.starts_with(broscribe_core::cleanup::OTHER_PROFILE)
            && details.contains("You can only dismiss this request here.")
            && details.contains("Dismissing this request deletes nothing.")
            && !details.contains("Try again"),
        "{preview}"
    );
    let args: Vec<_> = preview["dismiss_foreign"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert!(args.contains(&"--expect-entry"), "{preview}");
    assert!(args.contains(&"--from-other-profile"), "{preview}");
    assert!(lib.meeting_exists(&id).unwrap());
    let target = format!("meeting:{id}");
    for args in [
        vec!["cleanup", "retry", &target],
        vec!["cleanup", "retry", &target, "--take-over"],
        vec!["cleanup", "dismiss", &target],
    ] {
        let (code, out, err) = f.run(&args);
        assert_ne!(code, 0, "{out} {err}");
    }
    assert_eq!(f.json(&args)["state"], "dismissed");
    assert!(lib.meeting_exists(&id).unwrap());
    assert_eq!(
        f.json(&["cleanup", "list"])["pending"],
        serde_json::json!([])
    );
}

#[test]
fn r27_order_unwritable_recovery_preserves_every_file() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (_, staged_audio) = finished_job_with_copy(&f, &id);
    let lib = f.library();
    let dir = lib.meeting_dir(&id).unwrap();
    let month = dir.parent().unwrap();
    let record = dir.join("meeting.json");
    let before = std::fs::read(&record).unwrap();
    assert_eq!(
        f.json(&["delete", id.as_str(), "--dry-run"])["state"],
        "planned"
    );

    chmod(month, 0o555);
    chmod(lib.root(), 0o555);
    let (code, out, err) = f.run(&["--json", "delete", id.as_str(), "--yes"]);
    chmod(lib.root(), 0o755);
    chmod(month, 0o755);

    assert_ne!(code, 0, "{out} {err}");
    assert!(out.contains(broscribe_core::cleanup::PENDING_FILE), "{out}");
    assert!(staged_audio.is_file(), "{out} {err}");
    assert_eq!(std::fs::read(&record).unwrap(), before);
    let refusal: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(refusal["error"]["code"], "cleanup_recovery_unwritable");
}

#[test]
fn r27_order_retry_preserves_an_older_unreadable_meeting_request() {
    use broscribe_core::cleanup::{self, Doubt, Removal, Target};

    for use_alias in [false, true] {
        let f = Fixture::new();
        let id = copied_meeting(&f);
        let (_, staged_audio) = finished_job_with_copy(&f, &id);
        let lib = f.library().with_cleanup_profile(&f.data_dir());
        let dir = lib.meeting_dir(&id).unwrap();
        let recorded_dir = if use_alias {
            let alias = f.tmp.path().join("library-alias");
            std::os::unix::fs::symlink(lib.root(), &alias).unwrap();
            alias.join(dir.strip_prefix(lib.root()).unwrap())
        } else {
            dir.clone()
        };
        let target = Target::Meeting(id);
        let mut plan = Removal::new(target.clone(), None, &recorded_dir);
        plan.doubt(&recorded_dir, Doubt::Unreadable);
        lib.write(|tx| cleanup::put_pending(tx, &plan.pending().unwrap()))
            .unwrap();
        move_out(&f, &dir);
        let retry = f.json(&["cleanup", "retry", &target.key()]);
        assert_eq!(retry["state"], "pending", "{retry}");
        assert_meeting_record_needed(&retry, &recorded_dir);
        assert!(staged_audio.is_file());
    }
}

#[test]
fn r27_order_wait_after_partial_delete_keeps_the_started_state() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (job, staged_audio) = finished_job_with_copy(&f, &id);
    let lib = f.library();
    let dir = lib.meeting_dir(&id).unwrap();
    let q = Queue::open(lib.root()).unwrap();
    let sha = q.get(&job).unwrap().key;

    chmod(&dir, 0o555);
    let initial = f.json(&["delete", id.as_str(), "--yes"]);
    chmod(&dir, 0o755);
    assert_eq!(initial["pending"]["untouched"], false, "{initial}");
    assert!(!staged_audio.exists());

    let job = lib
        .write(|tx| q.enqueue(tx, "import", &sha, serde_json::json!({"sha256": sha})))
        .unwrap();
    let lease = q
        .claim(&lib, &job, f.deps.process.as_ref())
        .unwrap()
        .unwrap();
    let preview = f.json(&["delete", id.as_str(), "--dry-run"]);
    let confirmed = f.json(&["delete", id.as_str(), "--yes"]);
    lease.release(&lib).unwrap();
    for report in [preview, confirmed] {
        assert_eq!(report["pending"]["untouched"], false, "{report}");
        assert!(report["pending_wait"].is_string(), "{report}");
    }
}

#[test]
fn r27_order_legacy_preview_text_acknowledges_interrupted_deletion() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let marker_dir = f.lib().join(".deleting");
    std::fs::create_dir_all(&marker_dir).unwrap();
    std::fs::write(
        marker_dir.join(format!("{id}.json")),
        b"older fixture marker",
    )
    .unwrap();
    let (code, out, err) = f.run(&["delete", id.as_str(), "--dry-run"]);
    assert_eq!(code, 0, "{out} {err}");
    assert!(out.contains("The meeting isn’t fully deleted."), "{out}");
    assert!(!out.contains("Nothing was deleted"), "{out}");
}

#[test]
fn r31_foreign_dismiss_keeps_both_playback_caches() {
    use broscribe_core::ops::playback_cache_candidate;

    for (kind, delete) in [
        ("meeting", vec!["delete"]),
        ("recording", vec!["retention", "delete-now"]),
    ] {
        let mut f = Fixture::new();
        let id = copied_meeting(&f);
        let lib = f.library();
        let meeting = lib.load_meeting(&id).unwrap();
        let recording = meeting.recording.as_ref().unwrap();
        let audio = lib.meeting_dir(&id).unwrap().join(&recording.path);
        let origin =
            playback_cache_candidate(&f.cache_dir(), meeting.started_at, &recording.sha256, 1)
                .unwrap();
        let origin_dir = origin.parent().unwrap();
        std::fs::create_dir_all(origin_dir).unwrap();
        std::fs::write(&origin, b"origin playback").unwrap();
        list_playback_cache(&f, &id, &origin);
        chmod(origin_dir, 0o000);
        let pending = f.json(&[delete.as_slice(), &[id.as_str(), "--yes"]].concat());
        assert_eq!(
            pending["pending"]["items"][0]["path"].as_str(),
            origin.to_str(),
            "{pending}"
        );
        assert!(audio.is_file());

        f.deps.paths = Box::new(FakePaths::new(f.tmp.path().join("other-profile")));
        let own =
            playback_cache_candidate(&f.cache_dir(), meeting.started_at, &recording.sha256, 1)
                .unwrap();
        std::fs::create_dir_all(own.parent().unwrap()).unwrap();
        std::fs::write(&own, b"executing profile playback").unwrap();
        list_playback_cache(&f, &id, &own);
        let target = format!("{kind}:{id}");
        let result = f.json(&["cleanup", "dismiss", &target, "--from-other-profile"]);
        chmod(origin_dir, 0o700);
        assert_eq!(result["state"], "dismissed", "{result}");
        assert!(origin.is_file() && own.is_file() && audio.is_file());
        f.json(&[delete.as_slice(), &[id.as_str(), "--yes"]].concat());
        assert!(origin.is_file() && !own.exists() && !audio.exists());
    }
}

#[test]
fn r31_foreign_person_dismiss_keeps_both_photo_caches() {
    use broscribe_core::schema::Person;

    let mut f = Fixture::new();
    let meeting = copied_meeting(&f);
    let lib = f.library();
    let id = lib.new_person_id();
    lib.write(|tx| tx.save_person(&Person::new(id.clone(), "Fixture Person")))
        .unwrap();
    let photo = |data: PathBuf| {
        let path = data.join(format!("integrations/google/photos/2/{id}.img"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"synthetic photo").unwrap();
        path
    };
    let origin = photo(f.data_dir());
    let record = lib.meeting_dir(&meeting).unwrap().join("meeting.json");
    let original = std::fs::read(&record).unwrap();
    std::fs::write(&record, b"malformed").unwrap();
    let (_, failure) = json_fail(&f, &["people", "forget", id.as_str(), "--yes"]);
    assert_eq!(failure["error"]["code"], "cleanup_pending", "{failure}");
    std::fs::write(&record, original).unwrap();

    f.deps.paths = Box::new(FakePaths::new(f.tmp.path().join("other-profile")));
    let own = photo(f.data_dir());
    let result = f.json(&[
        "cleanup",
        "dismiss",
        &format!("person:{id}"),
        "--from-other-profile",
    ]);
    assert_eq!(result["state"], "dismissed", "{result}");
    assert!(lib.person_dir(&id).exists() && origin.is_file() && own.is_file());
}

#[test]
fn r27_profiles_parent_respects_foreign_recording_wait() {
    use broscribe_core::lifecycle as life;
    let mut f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let session = "s-synthetic-review";
    lib.write(|tx| {
        tx.update_meeting(&id, |m| {
            m.source = broscribe_core::schema::Source::Recording;
            m.source_id = Some(format!("recording:{session}"));
            Ok(())
        })
    })
    .unwrap();
    let journals = life::journal_root(&f.data_dir());
    let journal = journals.join(session);
    std::fs::create_dir_all(&journal).unwrap();
    std::fs::write(
        journal.join(life::SESSION_MANIFEST),
        serde_json::json!({"version": broscribe_core::lifecycle::SESSION_MANIFEST_VERSION, "session_id":session,"state":"recording","owner_pid":44,
            "started_at": lib.load_meeting(&id).unwrap().started_at,
            "meta": {"library_root": lib.root().canonicalize().unwrap()}})
        .to_string(),
    )
    .unwrap();
    {
        // As capture lists it and publication makes it the meeting's.
        use broscribe_core::ledger::{Kind, Owner, Store};
        let store = Store::journal(&journals, lib.root());
        store
            .record(&Owner::Session(session.into()), &journal, Kind::Journal)
            .unwrap();
        store.adopt(session, &id).unwrap();
    }
    let chunk = journal.join("synthetic.f32");
    std::fs::write(&chunk, [1, 2, 3]).unwrap();
    delete_immediately(&f);
    let wait = f.json(&["retention", "apply"]);
    assert_eq!(wait["pending"].as_array().unwrap().len(), 1, "{wait}");
    f.deps.paths = Box::new(FakePaths::new(f.tmp.path().join("other-profile")));
    let (code, out, _) = f.run(&["--json", "delete", id.as_str(), "--yes"]);
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("cleanup_other_profile"), "{out}");
    assert!(chunk.exists() && lib.meeting_exists(&id).unwrap());
}

#[test]
fn r33_foreign_corrupt_legacy_marker_lists_details_and_stays_dismissed() {
    let mut f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let marker = lib.root().join(".deleting").join(format!("{id}.json"));
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, b"corrupt marker").unwrap();
    let staged = lib.root().join(".deleted").join(id.as_str());
    std::fs::create_dir_all(&staged).unwrap();
    let audio = staged.join("audio.m4a");
    std::fs::write(&audio, b"synthetic staged audio").unwrap();
    let target = format!("meeting:{id}");
    let owner = f.data_dir();
    assert_eq!(
        f.json(&["cleanup", "list"])["pending"][0]["untouched"],
        false
    );
    f.deps.paths = Box::new(FakePaths::new(f.tmp.path().join("other-profile")));
    let (_, words, _) = f.run(&["cleanup", "list"]);
    let title = lib.load_meeting(&id).unwrap().title.unwrap();
    assert!(words.contains(&title), "{words}");
    assert!(
        words.contains("Some items may already have been removed."),
        "{words}"
    );
    let result = f.json(&["cleanup", "dismiss", &target, "--from-other-profile"]);
    assert_eq!(result["state"], "dismissed", "{result}");
    let details = result["details"].as_str().unwrap_or_default();
    assert!(details.contains(staged.to_str().unwrap()), "{result}");
    assert!(details.contains("no longer track"), "{result}");
    assert!(details.contains("Try again"), "{result}");
    assert!(audio.is_file());
    assert_eq!(
        f.json(&["cleanup", "list"])["pending"],
        serde_json::json!([])
    );
    assert_eq!(
        f.json(&["delete", id.as_str(), "--dry-run"])["state"],
        "planned"
    );
    f.deps.paths = Box::new(FakePaths::new(owner.parent().unwrap().to_path_buf()));
    assert_eq!(f.data_dir(), owner);
    assert_eq!(
        f.json(&["cleanup", "list"])["pending"],
        serde_json::json!([])
    );
    assert_eq!(std::fs::read(marker).unwrap(), b"corrupt marker");
    assert!(lib.meeting_exists(&id).unwrap());
}

#[test]
fn r28_why_ready_recording_preview_preserves_audio_under_either_policy() {
    for due in [true, false] {
        let mut f = Fixture::new();
        let id = copied_meeting(&f);
        if due {
            delete_immediately(&f);
        }
        let lib = f.library();
        let meeting = lib.load_meeting(&id).unwrap();
        let audio = lib
            .meeting_dir(&id)
            .unwrap()
            .join(meeting.recording.unwrap().path);
        let (_, staged_audio) = finished_job_with_copy(&f, &id);
        let blocker = staged_audio.parent().unwrap();
        let target = format!("recording:{id}");
        chmod(blocker, 0o000);
        let preview = f.json(&[
            "retention",
            "delete-now",
            id.as_str(),
            "--dry-run",
            "--record-refusal",
        ]);
        let blocked = f.json(&["cleanup", "retry", &target]);
        chmod(blocker, 0o700);
        assert_eq!(preview["pending"]["preview_only"], true, "{preview}");
        assert_eq!(blocked["pending"]["preview_only"], true, "{blocked}");
        let retry = f.json(&["cleanup", "retry", &target]);
        assert_eq!(
            (retry["state"].as_str(), audio.is_file()),
            (Some("confirm_recording"), true),
            "{retry}"
        );
        assert!(retry["recording_preview"]["recording_fence"].is_string());
        f.json(&["retention", "apply"]);
        assert!(audio.is_file());
        let list = f.json(&["cleanup", "list"]);
        let pending = &list["pending"][0];
        assert_eq!(pending["preview_only"], true);
        assert_eq!(pending["items"], serde_json::json!([]), "{list}");
        use broscribe_core::activity::{ActivityState, snapshot};
        let activity =
            snapshot(&lib, f.deps.process.as_ref(), broscribe_core::schema::now()).unwrap();
        let row = activity
            .items
            .iter()
            .find(|row| row.id == format!("cleanup-{target}"))
            .unwrap();
        assert_eq!(row.state, ActivityState::Queued);
        assert!(row.label.contains("needs confirmation"), "{row:?}");
        assert!(
            pending["advice"].as_str().unwrap().contains("confirm"),
            "{list}"
        );
        f.deps.paths = Box::new(FakePaths::new(f.tmp.path().join("other-profile")));
        let dismissed = f.json(&["cleanup", "dismiss", &target, "--from-other-profile"]);
        assert_eq!(dismissed["state"], "dismissed", "{dismissed}");
        assert!(audio.is_file());
        assert_eq!(
            f.json(&["retention", "delete-now", id.as_str(), "--yes"])["deleted"],
            true
        );
        assert!(!audio.is_file());
    }
}

#[test]
fn r27_legacy_request_uses_plural_words_and_names_the_earlier_deletion() {
    use broscribe_core::cleanup::{Doubt, Removal, Target};
    let mut removal = Removal::new(
        Target::Meeting(MeetingId::parse("m-0000a2").unwrap()),
        None,
        "index",
    );
    removal.doubt("library/.deleted/m-0000a2", Doubt::Legacy);
    removal.doubt("data/journal/s-0000a2", Doubt::Legacy);
    let pending = removal.pending().unwrap();
    assert_eq!(
        pending.summary(),
        "2 items remain from an earlier meeting deletion."
    );
    assert!(pending.details().contains("data/journal/s-0000a2"));
    assert!(pending.advice.starts_with("Move the listed items aside"));
}

#[test]
fn r27_legacy_removal_waits_for_live_job_and_recording() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (job, _) = finished_job_with_copy(&f, &id);
    let lib = f.library();
    let queue = Queue::open(lib.root()).unwrap();
    let sha = queue.get(&job).unwrap().key;
    lib.write(|tx| queue.restart_finished(tx, "import", &sha, serde_json::json!({"sha256":sha})))
        .unwrap();
    let holder = queue
        .claim(&lib, &job, f.deps.process.as_ref())
        .unwrap()
        .unwrap();
    let staged = lib.root().join(".deleted").join(id.as_str());
    std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
    std::fs::rename(lib.meeting_dir(&id).unwrap(), &staged).unwrap();
    let journal_root = f.data_dir().join("journal");
    let journal = journal_root.join("s-0000a2");
    std::fs::create_dir_all(&journal).unwrap();
    let manifest = journal.join(broscribe_core::lifecycle::SESSION_MANIFEST);
    std::fs::write(
        &manifest,
        br#"{"version":1,"session_id":"s-0000a2","state":"recording","owner_pid":44}"#,
    )
    .unwrap();
    let marker = lib.root().join(".deleting").join(format!("{id}.json"));
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(
        &marker,
        serde_json::json!({
            "meeting_id": id, "journal_root": journal_root, "session_id": "s-0000a2",
            "owns_journal": true, "revoked": [job], "created_at": broscribe_core::schema::now(),
        })
        .to_string(),
    )
    .unwrap();

    f.json(&["cleanup", "list"]);
    let pending = broscribe_core::cleanup::pending_entries(lib.root())
        .unwrap()
        .remove(0);
    assert!(
        pending
            .advice
            .starts_with("Wait for the job and the recording"),
        "{pending:?}"
    );
    assert!(
        !pending
            .recovery_items()
            .any(|item| item.path == queue.job_dir(&job) || item.path == journal)
    );
    let pending_path = lib.root().join(broscribe_core::cleanup::PENDING_FILE);
    let mut old = pending.clone();
    for item in &mut old.items {
        item.reason = broscribe_core::cleanup::Doubt::Legacy;
    }
    std::fs::write(&pending_path, serde_json::to_vec(&[old]).unwrap()).unwrap();
    let (code, words, _) = f.run(&["cleanup", "list"]);
    assert_eq!(code, 0, "{words}");
    assert!(
        words.contains("Wait for the job and the recording"),
        "{words}"
    );
    assert!(
        !words.contains(queue.job_dir(&job).to_str().unwrap()),
        "{words}"
    );
    assert!(!words.contains(journal.to_str().unwrap()), "{words}");
    std::fs::write(&pending_path, serde_json::to_vec(&[pending]).unwrap()).unwrap();
    move_out(&f, &marker);
    holder.release(&lib).unwrap();
    std::fs::write(
        &manifest,
        br#"{"version":1,"session_id":"s-0000a2","state":"stopped","owner_pid":44}"#,
    )
    .unwrap();
    let retry = f.json(&["cleanup", "retry", &format!("meeting:{id}")]);
    assert_pending(&retry, &queue.job_dir(&job), "legacy");
    assert_pending(&retry, &journal, "legacy");
    assert!(staged.exists() && journal.exists() && queue.job_dir(&job).exists());
}

#[test]
fn r27_deletion_repair_lists_legacy_requests_successfully() {
    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let marker = lib.root().join(".deleting/m-0000a2.json");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, "old marker").unwrap();
    let preview = f.json(&["library", "repair", "--only", "deletions", "--dry-run"]);
    let (code, answer) = json_fail(
        &f,
        &[
            "library",
            "repair",
            "--only",
            "deletions",
            "--yes",
            "--expect-preview",
            preview["preview_confirmation"].as_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{answer}");
    let report = &answer["scopes"]["deletions"];
    assert_eq!(report["status"], "done");
    assert_eq!(report["pending"], 1);
    assert!(marker.is_file());
}

#[test]
fn r27_damaged_pending_list_explains_how_to_recover() {
    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let path = lib.root().join(broscribe_core::cleanup::PENDING_FILE);
    std::fs::write(&path, "broken fixture json").unwrap();
    let (_, answer) = json_fail(&f, &["cleanup", "list"]);
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("Activity") && message.contains("damaged"),
        "{answer}"
    );
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "broken fixture json"
    );
}

#[test]
fn r27_forget_preserves_model_evidence_until_recheck_is_recorded() {
    use broscribe_core::schema::{self, Person, Voiceprints};
    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let id = lib.new_person_id();
    let p = Person::new(id.clone(), "Fixture Person");
    let mut prints = Voiceprints::empty(id.clone());
    prints.embeddings.push(serde_json::from_value(serde_json::json!({
        "id":"synthetic-model-sample","model":"synthetic-model","dim":1,"vector_b64":schema::encode_vector(&[1.0]),
        "source":{"kind":"enrollment","start":0.0,"end":2.0},"strength":"confirmed","created_at":schema::now()
    })).unwrap());
    lib.write(|tx| {
        tx.save_person(&p)?;
        tx.save_voiceprints(&prints)
    })
    .unwrap();
    let readings = lib.person_dir(&id).join("enrollment");
    std::fs::create_dir(&readings).unwrap();
    std::fs::write(readings.join("reading.wav"), b"synthetic audio").unwrap();
    let voiceprints = lib.person_dir(&id).join("voiceprints.json");
    chmod(&voiceprints, 0);
    let result = f.run(&["--json", "people", "forget", id.as_str(), "--yes"]);
    assert!(voiceprints.is_file(), "{result:?}");
    chmod(&voiceprints, 0o600);
    assert_ne!(result.0, 0, "{result:?}");
    assert!(lib.load_person(&id).is_ok() && readings.is_dir());
    let list = f.json(&["cleanup", "list"]);
    assert_eq!(list["pending"][0]["untouched"], true, "{list}");
    let advice = list["pending"][0]["advice"].as_str().unwrap();
    assert!(advice.contains("Restore access"), "{advice}");

    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(b"fixture person");
    let key: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let block = lib
        .root()
        .join(broscribe_core::ops::FORGOTTEN_DIR)
        .join(key);
    std::fs::create_dir_all(&block).unwrap();
    let args = ["cleanup", "retry", &format!("person:{id}")];
    let retry = f.json(&args);
    assert_eq!(retry["state"], "pending", "{retry}");
    assert!(!readings.exists(), "an earlier unlink already committed");
    assert!(voiceprints.is_file());
    std::fs::remove_dir(&block).unwrap();
    let retry = f.json(&args);
    assert_eq!(retry["state"], "deleted", "{retry}");
    let request = &retry["forget"]["learning"][0];
    let job_id = request["job_id"]
        .as_str()
        .expect("a model recheck was requested");
    let queue = Queue::open(lib.root()).unwrap();
    let job = queue.get(&job_id.parse().unwrap()).unwrap();
    assert_eq!(job.kind, broscribe_core::learning::REIDENTIFY_KIND);
    assert_eq!(job.input["model"], "synthetic-model");
}

#[test]
fn r24_unreadable_list_after_partial_meeting_deletion() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let named = f.json(&["speakers", "name", id.as_str(), "S1", "Fixture Person"]);
    let person = broscribe_core::PersonId::parse(named["person_id"].as_str().unwrap()).unwrap();
    assert!(
        lib.load_voiceprints(&person)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.source.meeting_id.as_ref() == Some(&id))
    );
    let pending = lib.root().join(broscribe_core::cleanup::PENDING_FILE);
    std::fs::write(&pending, b"broken fixture json").unwrap();
    let folder = lib.person_dir(&person);
    chmod(&folder, 0o555);
    let (_, error) = json_fail(&f, &["delete", id.as_str(), "--yes"]);
    chmod(&folder, 0o755);
    assert_eq!(error["error"]["code"], "schema");
    assert!(lib.meeting_exists(&id).unwrap());
    assert_eq!(std::fs::read(&pending).unwrap(), b"broken fixture json");
}

#[test]
fn r24_partial_recursive_folder_result() {
    use broscribe_core::schema::{self, Meeting, ProcessingStatus, Source};
    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let id = MeetingId::random();
    let mut m = Meeting::new(id.clone(), Source::Import, schema::now());
    m.processing.status = ProcessingStatus::Done;
    let dir = lib
        .write(|tx| {
            let dir = tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Ok(dir)
        })
        .unwrap();
    let transcript = dir.join("meeting.json");
    assert!(transcript.is_file());
    let parent = dir.parent().unwrap();
    let artifact = dir.join("fixture-note.txt");
    std::fs::write(&artifact, "synthetic").unwrap();
    // A file BroScribe made for the meeting, as its writer lists it.
    broscribe_core::ledger::Store::library(lib.root())
        .record(
            &broscribe_core::ledger::Owner::Meeting(id.clone()),
            &artifact,
            broscribe_core::ledger::Kind::Sidecar,
        )
        .unwrap();
    chmod(parent, 0o555);
    let v = f.json(&["delete", id.as_str(), "--yes"]);
    chmod(parent, 0o755);
    assert_eq!(v["state"], "cleanup_pending", "{v}");
    assert_eq!(v["pending"]["untouched"], false, "{v}");
    assert!(
        dir.exists() && (!artifact.exists() || !transcript.exists()),
        "{v}"
    );
    let retry = f.json(&["cleanup", "retry", &format!("meeting:{id}")]);
    assert_eq!(retry["state"], "deleted", "{retry}");
    assert!(!dir.exists());
}

#[test]
fn r24_forget_partial_hint_feedback() {
    use broscribe_core::schema::Person;
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let pid = lib.new_person_id();
    lib.write(|tx| tx.save_person(&Person::new(pid.clone(), "Fixture Person")))
        .unwrap();
    let hints = owned_hints(
        &lib,
        "partial",
        serde_json::json!([{"person_key":"fixture person"}]),
    );
    let file = lib.meeting_dir(&id).unwrap().join("meeting.json");
    chmod(&file, 0);
    let (_, blocked) = json_fail(&f, &["people", "forget", pid.as_str(), "--yes"]);
    chmod(&file, 0o600);
    assert_eq!(blocked["error"]["code"], "cleanup_pending");
    chmod(&hints, 0);
    let retry = f.json(&["cleanup", "retry", &format!("person:{pid}")]);
    chmod(&hints, 0o600);
    assert_eq!(retry["state"], "pending", "{retry}");
    assert_eq!(
        retry["forget"]["hints_unscrubbed"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "{retry}"
    );
    assert!(
        std::fs::read_to_string(&hints)
            .unwrap()
            .contains("fixture person")
    );
    assert_eq!(
        f.json(&["cleanup", "list"])["pending"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let done = f.json(&["cleanup", "retry", &format!("person:{pid}")]);
    assert_eq!(done["state"], "deleted");
}

#[test]
fn r24_moving_profile_keeps_unfenced_hint() {
    use broscribe_core::{ops, schema::Person};
    let f = Fixture::new();
    let lib = Library::open(f.lib()).unwrap();
    let id = lib.new_person_id();
    let p = Person::new(id.clone(), "Fixture Person");
    lib.write(|tx| tx.save_person(&p)).unwrap();
    let hints = owned_hints(
        &lib,
        "moved",
        serde_json::json!([{
            "person_key": "fixture person", "name": "Fixture Person",
            "samples": [{"vector_b64":"AACAPgAAQD8="}],
        }]),
    );
    let profile = lib.person_dir(&id).join("person.md");
    chmod(&profile, 0);
    let (_, fail) = json_fail(&f, &["people", "forget", id.as_str(), "--yes"]);
    assert_eq!(fail["error"]["code"], "cleanup_pending", "{fail}");
    let target = format!("person:{id}");
    let list = f.json(&["cleanup", "list"]);
    assert_eq!(
        list["pending"][0]["items"][0]["path"],
        profile.to_str().unwrap(),
        "{list}"
    );
    move_out(&f, &profile);
    let retry = f.json(&["cleanup", "retry", &target]);
    assert_eq!(retry["state"], "pending", "{retry}");
    assert!(
        ops::forgotten_since(&lib, "fixture person")
            .unwrap()
            .is_none()
    );
    assert!(
        std::fs::read_to_string(&hints)
            .unwrap()
            .contains("AACAPgAAQD8=")
    );
}

fn r28_journal(f: &Fixture, session: &str, state: &str) -> PathBuf {
    let dir = broscribe_core::lifecycle::journal_root(&f.data_dir()).join(session);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("session.json"),
        serde_json::json!({
            "version": broscribe_core::lifecycle::SESSION_MANIFEST_VERSION, "session_id": session, "state": state, "owner_pid": 44,
            "started_at": "2026-01-01T00:00:00Z",
            "meta": {"library_root": f.library().root().canonicalize().unwrap()},
        })
        .to_string(),
    )
    .unwrap();
    dir
}

#[test]
fn r33_foreign_discard_keeps_its_title_and_can_publish_after_dismissal() {
    use broscribe_core::lifecycle as life;
    let mut f = Fixture::new();
    copied_meeting(&f);
    let session = "s-20260101-000000-abcd";
    let origin = f.data_dir();
    let root = life::journal_root(&origin);
    let journal = r28_journal(&f, session, "stopped");
    let lib = f.library().with_cleanup_profile(&origin);
    life::set_session_title(&lib, &root, session, "Transit planning", || Ok(())).unwrap();
    life::write_discard_intent(&root, session).unwrap();
    let intent = life::discard_intent_path(&root, session).unwrap();
    let mut bytes: Value = serde_json::from_slice(&std::fs::read(&intent).unwrap()).unwrap();
    bytes["created_at"] =
        serde_json::json!(broscribe_core::schema::now() + chrono::TimeDelta::hours(1));
    std::fs::write(&intent, serde_json::to_vec(&bytes).unwrap()).unwrap();
    let opts = life::DeleteOptions {
        journal_root: root,
        cache_dir: None,
    };
    let report = life::discard_session(
        &lib,
        f.deps.process.as_ref(),
        &opts,
        session,
        life::CaptureOwnership::Agent { live: true },
    )
    .unwrap();
    assert_eq!(
        report.pending.unwrap().title.as_deref(),
        Some("Transit planning")
    );
    let offline = f.tmp.path().join("offline-profile");
    std::fs::rename(&origin, &offline).unwrap();
    f.deps.paths = Box::new(FakePaths::new(f.tmp.path().join("profile-b")));
    let other = r28_journal(&f, session, "stopped").join("mic-0001.f32");
    std::fs::write(&other, b"other profile audio").unwrap();
    let target = format!("session:{session}");
    let retry = json_fail(&f, &["cleanup", "retry", &target]).1;
    assert_eq!(retry["error"]["code"], "cleanup_other_profile");
    let consequence =
        "The recording will be kept so BroScribe can transcribe it and save it as a meeting.";
    let (code, listing, _) = f.run(&["cleanup", "list"]);
    assert_eq!(code, 0);
    assert!(listing.contains(consequence), "{listing}");
    let list = lib.root().join(broscribe_core::cleanup::PENDING_FILE);
    let before_dismissal = std::fs::read(&list).unwrap();
    let dismissed = f.json(&["cleanup", "dismiss", &target, "--from-other-profile"]);
    assert_eq!(dismissed["state"], "dismissed", "{dismissed}");
    assert_eq!(dismissed["consequence"], consequence);
    std::fs::rename(offline, &origin).unwrap();
    f.deps.paths = Box::new(FakePaths::new(origin.parent().unwrap().to_path_buf()));
    assert_eq!(f.data_dir(), origin);
    assert_eq!(
        f.json(&["cleanup", "list"])["pending"],
        serde_json::json!([])
    );
    assert!(life::has_discard_intent(&opts.journal_root, session));
    assert!(!life::publication_blocked(lib.root(), &journal, session));
    assert!(
        life::diagnose(&lib, &origin, f.deps.process.as_ref())
            .unwrap()
            .pending_discards
            .is_empty()
    );
    assert!(journal.is_dir() && other.is_file());
    std::fs::rename(&list, f.tmp.path().join("list-set-aside")).unwrap();
    assert!(life::check_publication(lib.root(), &journal, session).is_ok());
    assert!(
        !life::active_discard_intents(lib.root(), &opts.journal_root)
            .unwrap()
            .contains(&session.to_owned())
    );
    life::discard_session(
        &lib,
        f.deps.process.as_ref(),
        &opts,
        session,
        life::CaptureOwnership::Agent { live: false },
    )
    .unwrap();
    assert!(journal.is_dir() && other.is_file());

    std::fs::write(&list, before_dismissal).unwrap();
    assert!(life::check_publication(lib.root(), &journal, session).is_ok());
    assert!(
        broscribe_core::cleanup::pending_entries(lib.root())
            .unwrap()
            .is_empty()
    );

    life::write_discard_intent(&opts.journal_root, session).unwrap();
    assert!(life::publication_blocked(lib.root(), &journal, session));
}

fn pending_discard(f: &Fixture, session: &str, preupgrade: bool) -> (Library, PathBuf, PathBuf) {
    use broscribe_core::lifecycle as life;
    copied_meeting(f);
    let journal = r28_journal(f, session, "stopped");
    let lib = f.library().with_cleanup_profile(&f.data_dir());
    let opts = life::DeleteOptions {
        journal_root: life::journal_root(&f.data_dir()),
        cache_dir: None,
    };
    life::write_discard_intent(&opts.journal_root, session).unwrap();
    let intent = life::discard_intent_path(&opts.journal_root, session).unwrap();
    if preupgrade {
        std::fs::remove_file(intent.with_extension("fence")).unwrap();
    }
    assert!(
        life::discard_session(
            &lib,
            f.deps.process.as_ref(),
            &opts,
            session,
            life::CaptureOwnership::Agent { live: true },
        )
        .unwrap()
        .pending
        .is_some()
    );
    (lib, journal, intent)
}

#[test]
fn discard_fence_survives_moving_intent_and_unreadable_list() {
    use broscribe_core::lifecycle as life;
    let mut f = Fixture::new();
    let session = "s-20260301-100000-abcd";
    let (lib, journal, intent) = pending_discard(&f, session, false);
    let unrelated = r28_journal(&f, "s-20260301-100000-abce", "stopped");
    std::fs::rename(intent, f.tmp.path().join("moved-intent")).unwrap();
    assert!(life::check_publication(lib.root(), &journal, session).is_err());

    let list = lib.root().join(broscribe_core::cleanup::PENDING_FILE);
    chmod(&list, 0);
    let blocked = life::check_publication(lib.root(), &journal, session);
    let allowed = life::check_publication(lib.root(), &unrelated, "s-20260301-100000-abce");
    chmod(&list, 0o600);
    assert!(blocked.is_err());
    assert!(allowed.is_ok());
    assert!(life::check_publication(lib.root(), &journal, session).is_err());

    f.deps.paths = Box::new(FakePaths::new(f.tmp.path().join("peer")));
    let target = format!("session:{session}");
    assert_eq!(
        f.json(&["cleanup", "dismiss", &target, "--from-other-profile"])["state"],
        "dismissed"
    );
    chmod(&list, 0);
    let allowed = life::check_publication(lib.root(), &journal, session);
    chmod(&list, 0o600);
    assert!(allowed.is_ok());
}

#[test]
fn cleanup_list_preserves_older_discard_decisions_before_repair() {
    use broscribe_core::lifecycle as life;
    let f = Fixture::new();
    let session = "s-20260301-100000-abcd";
    let (lib, journal, intent) = pending_discard(&f, session, true);
    f.json(&["cleanup", "list"]);
    let list = lib.root().join(broscribe_core::cleanup::PENDING_FILE);
    std::fs::rename(&intent, f.tmp.path().join("intent-aside")).unwrap();
    chmod(&list, 0);
    let blocked = life::publication_blocked(lib.root(), &journal, session);
    chmod(&list, 0o600);
    assert!(blocked);

    let mut entries: Value = serde_json::from_slice(&std::fs::read(&list).unwrap()).unwrap();
    entries[0]["dismissed_at"] = serde_json::json!(broscribe_core::schema::now());
    entries[0]["items"] = serde_json::json!([]);
    std::fs::write(&list, entries.to_string()).unwrap();
    f.json(&["cleanup", "list"]);
    std::fs::rename(&list, f.tmp.path().join("list-aside")).unwrap();
    assert!(!life::publication_blocked(lib.root(), &journal, session));
}

#[test]
fn r92_retry_dismisses_an_untouched_preview_when_audio_is_gone() {
    use broscribe_core::ledger::{Owner, Store};

    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let audio = lib
        .meeting_audio_path(&lib.load_meeting(&id).unwrap())
        .unwrap()
        .unwrap();
    let ledger = Store::library(lib.root()).file(&Owner::Meeting(id.clone()));
    let saved_ledger = std::fs::read(&ledger).unwrap();
    std::fs::write(&ledger, b"{ damaged").unwrap();
    let preview = f.json(&[
        "retention",
        "delete-now",
        id.as_str(),
        "--dry-run",
        "--record-refusal",
    ]);
    assert_eq!(preview["pending"]["preview_only"], true, "{preview}");
    assert_eq!(preview["pending"]["untouched"], true, "{preview}");

    std::fs::remove_file(audio).unwrap();
    std::fs::write(&ledger, &saved_ledger).unwrap();
    assert!(
        broscribe_core::ops::mark_recording_missing(&lib, &id)
            .unwrap()
            .is_some()
    );
    let restored_ledger = std::fs::read(&ledger).unwrap();
    let target = format!("recording:{id}");
    let retry = f.json(&["cleanup", "retry", &target]);
    assert_eq!(retry["state"], "gone", "{retry}");
    assert_eq!(
        f.json(&["cleanup", "list"])["pending"],
        serde_json::json!([])
    );
    assert_eq!(std::fs::read(ledger).unwrap(), restored_ledger);
    assert!(lib.meeting_exists(&id).unwrap());
}

#[test]
fn r33_dismissal_invalidates_a_ready_recording_confirmation() {
    let mut f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let audio = lib
        .meeting_dir(&id)
        .unwrap()
        .join(lib.load_meeting(&id).unwrap().recording.unwrap().path);
    let (_, staged_audio) = finished_job_with_copy(&f, &id);
    let blocker = staged_audio.parent().unwrap();
    chmod(blocker, 0);
    f.json(&[
        "retention",
        "delete-now",
        id.as_str(),
        "--dry-run",
        "--record-refusal",
    ]);
    chmod(blocker, 0o700);
    let target = format!("recording:{id}");
    let ready = f.json(&["cleanup", "retry", &target]);
    let fence = ready["recording_preview"]["recording_fence"]
        .as_str()
        .unwrap();
    let origin = f.data_dir();
    let owner = lib.with_cleanup_profile(&origin);
    let key = broscribe_core::cleanup::Target::Recording(id.clone());
    owner
        .write(|tx| {
            let mut request = broscribe_core::cleanup::pending_entry(tx.root(), &key)?.unwrap();
            request.advice = "Review the updated synthetic request.".into();
            broscribe_core::cleanup::put_pending(tx, &request)
        })
        .unwrap();
    let confirm = [
        "--json",
        "retention",
        "delete-now",
        id.as_str(),
        "--yes",
        "--expected-recording",
        fence,
    ];
    assert_ne!(f.run(&confirm).0, 0);
    assert!(audio.is_file());
    f.deps.paths = Box::new(FakePaths::new(f.tmp.path().join("profile-b")));
    f.json(&["cleanup", "dismiss", &target, "--from-other-profile"]);
    f.deps.paths = Box::new(FakePaths::new(origin.parent().unwrap().to_path_buf()));
    let (code, out, _) = f.run(&confirm);
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("dismissed"), "{out}");
    assert!(audio.is_file());
}

#[test]
fn r28_moved_discard_intent_preserves_fence_and_journal_only_scope() {
    use broscribe_core::{lifecycle as life, schema::ProcessingStatus};
    let f = Fixture::new();
    let session = "s-0000a2";
    let id = recording_meeting(&f, session, ProcessingStatus::Provisional);
    let journal = r28_journal(&f, session, "stopped");
    let root = life::journal_root(&f.data_dir());
    list_session_journal(&f.library(), &root, session, &journal);
    life::write_legacy_discard_intent(&root, session).unwrap();
    let intent = life::discard_intent_path(&root, session).unwrap();
    let opts = life::DeleteOptions {
        journal_root: root,
        cache_dir: None,
    };
    chmod(&intent, 0);
    let blocked = life::discard_session(
        &f.library().with_cleanup_profile(&f.data_dir()),
        f.deps.process.as_ref(),
        &opts,
        session,
        life::CaptureOwnership::Agent { live: false },
    );
    chmod(&intent, 0o600);
    let entry = blocked.unwrap().pending.unwrap();
    let moved = f.tmp.path().join("moved-intent");
    std::fs::rename(&intent, &moved).unwrap();
    let blocked = life::check_publication(f.library().root(), &journal, session).is_err();
    let target = format!("session:{session}");
    let retry = f.json(&["cleanup", "retry", &target]);
    assert!(
        blocked && retry["state"] == "pending" && f.library().meeting_exists(&id).unwrap(),
        "{retry}"
    );
    assert!(
        entry.advice.starts_with("Restore") && journal.is_dir(),
        "{entry:?}"
    );
    std::fs::rename(moved, intent).unwrap();
    assert_eq!(f.json(&["cleanup", "retry", &target])["state"], "deleted");
    assert!(!journal.exists() && f.library().meeting_exists(&id).unwrap());
}

#[test]
fn r28_retention_requires_the_record_that_identifies_staged_audio() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (_, audio) = finished_job_with_copy(&f, &id);
    delete_immediately(&f);
    let dir = f.library().meeting_dir(&id).unwrap();
    let record = dir.join("meeting.json");
    chmod(&record, 0);
    let response = f.json(&["retention", "apply", "--meeting", id.as_str()]);
    chmod(&record, 0o600);
    let moved = f.tmp.path().join("moved-meeting");
    std::fs::rename(&dir, &moved).unwrap();
    let target = format!("recording:{id}");
    let retry = f.json(&["cleanup", "retry", &target]);
    assert_eq!(retry["state"], "pending", "{response} {retry}");
    assert_meeting_record_needed(
        &serde_json::json!({"pending": response["pending"][0]}),
        &dir,
    );
    assert_meeting_record_needed(&retry, &dir);
    assert!(audio.is_file());
    std::fs::rename(moved, dir).unwrap();
    assert_eq!(f.json(&["cleanup", "retry", &target])["state"], "deleted");
    assert!(!audio.exists());
}

#[test]
fn r37_older_legacy_request_with_a_missing_marker_keeps_tracking_leftovers() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let (job, audio) = finished_job_with_copy(&f, &id);
    let staged = lib.root().join(".deleted").join(id.as_str());
    std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
    let live = lib.meeting_dir(&id).unwrap();
    std::fs::rename(&live, &staged).unwrap();
    let marker = lib.root().join(".deleting").join(format!("{id}.json"));
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, serde_json::json!({
        "meeting_id": id, "journal_root": broscribe_core::lifecycle::journal_root(&f.data_dir()),
        "finished": [job], "created_at": broscribe_core::schema::now(),
    }).to_string()).unwrap();
    chmod(&marker, 0);
    f.json(&["cleanup", "list"]);
    chmod(&marker, 0o600);
    let pending = lib.root().join(broscribe_core::cleanup::PENDING_FILE);
    let mut entries: Value = serde_json::from_slice(&std::fs::read(&pending).unwrap()).unwrap();
    let alias = f.tmp.path().join("library-alias");
    std::os::unix::fs::symlink(lib.root(), &alias).unwrap();
    for item in entries[0]["items"].as_array_mut().unwrap() {
        item["reason"] = "legacy".into();
        if item["path"] == serde_json::json!(marker) {
            item["path"] = serde_json::json!(alias.join(marker.strip_prefix(lib.root()).unwrap()));
        }
    }
    std::fs::write(&pending, entries.to_string()).unwrap();
    let moved_marker = f.tmp.path().join("moved-older-marker");
    std::fs::rename(&marker, &moved_marker).unwrap();
    move_out(&f, &staged);

    let target = format!("meeting:{id}");
    let retry = f.json(&["cleanup", "retry", &target]);
    assert_eq!(
        retry["pending"]["items"],
        serde_json::json!([{"path": marker, "reason": "restore_removal_record"}])
    );
    assert!(audio.exists());
    std::fs::rename(&moved_marker, &marker).unwrap();
    let retry = f.json(&["cleanup", "retry", &target]);
    assert_pending(&retry, audio.parent().unwrap(), "legacy");
    move_out(&f, &marker);
    move_out(&f, audio.parent().unwrap());
    std::fs::create_dir_all(&live).unwrap();
    let unlisted = live.join("unlisted.wav");
    std::fs::write(&unlisted, b"synthetic audio").unwrap();
    let retry = f.json(&["cleanup", "retry", &target]);
    assert_eq!(retry["state"], "deleted");
    assert_eq!(
        retry["left_in_place"][0]["path"],
        serde_json::json!(unlisted)
    );
    assert!(unlisted.is_file());
}

#[test]
fn r28_legacy_marker_requires_restoration_and_keeps_discovered_obligations() {
    use broscribe_core::lifecycle as life;
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let (job, audio) = finished_job_with_copy(&f, &id);
    let staged = lib.root().join(".deleted").join(id.as_str());
    std::fs::create_dir_all(staged.parent().unwrap()).unwrap();
    std::fs::rename(lib.meeting_dir(&id).unwrap(), &staged).unwrap();
    let session = "s-0000a2";
    let journal = r28_journal(&f, session, "stopped");
    let root = life::journal_root(&f.data_dir());
    life::write_legacy_discard_intent(&root, session).unwrap();
    let intent = life::discard_intent_path(&root, session).unwrap();
    let marker = lib.root().join(".deleting").join(format!("{id}.json"));
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(
        &marker,
        serde_json::json!({"meeting_id": id, "journal_root": root,
        "session_id": session, "owns_journal": true, "finished": [job],
        "created_at": broscribe_core::schema::now()})
        .to_string(),
    )
    .unwrap();
    chmod(&marker, 0);
    let response = f.json(&["cleanup", "list"]);
    chmod(&marker, 0o600);
    let moved = f.tmp.path().join("moved-marker");
    std::fs::rename(&marker, &moved).unwrap();
    move_out(&f, &staged);
    let target = format!("meeting:{id}");
    let retry = f.json(&["cleanup", "retry", &target]);
    assert_eq!(retry["state"], "pending", "{response} {retry}");
    assert!(
        response["pending"][0]["advice"]
            .as_str()
            .unwrap()
            .starts_with("Restore"),
        "{response}"
    );
    std::fs::rename(&moved, &marker).unwrap();
    // Older entries classified unreadable markers as ordinary legacy items.
    let pending = lib.root().join(broscribe_core::cleanup::PENDING_FILE);
    let mut entries: Value = serde_json::from_slice(&std::fs::read(&pending).unwrap()).unwrap();
    for item in entries[0]["items"].as_array_mut().unwrap() {
        if item["reason"] == "restore_removal_record" {
            item["reason"] = "legacy".into();
        }
    }
    std::fs::write(&pending, entries.to_string()).unwrap();
    f.json(&["cleanup", "list"]);
    std::fs::rename(&marker, moved).unwrap();
    let retry = f.json(&["cleanup", "retry", &target]);
    assert_pending(
        &retry,
        &Queue::open(lib.root()).unwrap().job_dir(&job),
        "legacy",
    );
    assert_pending(&retry, &journal, "legacy");
    assert_pending(&retry, &intent, "legacy");
    assert!(audio.is_file());
}

#[test]
fn r42_unreadable_owned_meeting_record_requires_restoration_and_a_fresh_confirmation() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let dir = lib.meeting_dir(&id).unwrap();
    let record = dir.join("meeting.json");
    let attachment = dir.join("personal-notes.txt");
    std::fs::write(&attachment, b"Synthetic personal notes").unwrap();
    let preview = f.json(&["delete", id.as_str(), "--dry-run"]);
    let token = preview["preview_confirmation"].as_str().unwrap();
    let confirm = |token| f.json(&["delete", id.as_str(), "--yes", "--expect-preview", token]);

    chmod(&record, 0);
    let blocked = confirm(token);
    assert_eq!(blocked["preview_changed"], true, "{blocked}");
    assert_eq!(blocked["state"], "cleanup_pending", "{blocked}");
    assert_eq!(blocked["pending"]["untouched"], true, "{blocked}");
    assert!(blocked["preview_confirmation"].is_null(), "{blocked}");
    assert_meeting_record_needed(&blocked, &record);
    assert!(record.is_file() && attachment.is_file());

    chmod(&record, 0o600);
    // The dialog's Try again uses the same read-only preview command.
    let retry = f.json(&["delete", id.as_str(), "--dry-run"]);
    assert_eq!(retry["state"], "planned", "{retry}");
    assert!(record.is_file() && attachment.is_file());
    let result = confirm(retry["preview_confirmation"].as_str().unwrap());
    assert_eq!(result["state"], "deleted", "{result}");
    assert!(!record.exists());
    assert_eq!(
        std::fs::read(&attachment).unwrap(),
        b"Synthetic personal notes"
    );
}

#[test]
fn r41_meeting_confirmation_binds_job_children() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (_, staged) = finished_job_with_copy(&f, &id);
    let preview = f.json(&["delete", id.as_str(), "--dry-run"]);
    let late = staged.with_file_name("new-recording.wav");
    std::fs::write(&late, b"synthetic recording").unwrap();
    let fresh = f.json(&[
        "delete",
        id.as_str(),
        "--yes",
        "--expect-preview",
        preview["preview_confirmation"].as_str().unwrap(),
    ]);
    assert_eq!(fresh["preview_changed"], true, "{fresh}");
    assert!(staged.is_file() && late.is_file());
}

#[test]
fn policy_preview_counts_staged_audio_with_changed_main_recording() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let main = lib
        .meeting_dir(&id)
        .unwrap()
        .join(lib.load_meeting(&id).unwrap().recording.unwrap().path);
    std::fs::write(&main, b"changed synthetic main WAV").unwrap();
    let (_, staged) = finished_job_with_copy(&f, &id);
    let preview = f.json(&["retention", "apply", "--dry-run", "--policy", "processed"]);
    assert_eq!(preview["recordings"], 0, "{preview}");
    assert_eq!(preview["recording_files"], 1, "{preview}");
    assert!(staged.is_file());
    assert!(main.is_file());
}

#[test]
fn r41_batch_retention_confirmation_binds_staged_audio() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let (_, staged) = finished_job_with_copy(&f, &id);
    let bytes = std::fs::read(&staged).unwrap();
    std::fs::remove_file(&staged).unwrap();
    delete_immediately(&f);
    let preview = f.json(&["retention", "apply", "--meeting", id.as_str(), "--dry-run"]);
    std::fs::write(&staged, bytes).unwrap();
    let (code, result) = json_fail(
        &f,
        &[
            "retention",
            "apply",
            "--meeting",
            id.as_str(),
            "--expect-preview",
            preview["preview_confirmation"].as_str().unwrap(),
        ],
    );
    assert_ne!(code, 0, "{result}");
    assert_eq!(result["error"]["code"], "preview_changed", "{result}");
    assert!(staged.is_file());
}

#[test]
fn r41_repaired_recording_confirmation_binds_current_request_and_plan() {
    for changed in [false, true] {
        let f = Fixture::new();
        let id = copied_meeting(&f);
        let (_, staged) = finished_job_with_copy(&f, &id);
        let blocker = staged.parent().unwrap();
        chmod(blocker, 0);
        let blocked = f.json(&[
            "retention",
            "delete-now",
            id.as_str(),
            "--dry-run",
            "--record-refusal",
        ]);
        chmod(blocker, 0o700);
        assert_eq!(blocked["pending"]["preview_only"], true);
        let ready = f.json(&["cleanup", "retry", &format!("recording:{id}")]);
        let token = ready["recording_preview"]["recording_fence"]
            .as_str()
            .unwrap();
        if changed {
            std::fs::write(&staged, [4, 5, 6]).unwrap();
        }
        let result = f.json(&[
            "retention",
            "delete-now",
            id.as_str(),
            "--yes",
            "--expected-recording",
            token,
        ]);
        if changed {
            assert_eq!(result["preview_changed"], true, "{result}");
        } else {
            assert_eq!(result["deleted"], true, "{result}");
        }
        assert_eq!(staged.is_file(), changed);
    }
}

#[test]
fn r41_delete_now_reports_the_saved_keep_override() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let before = lib.load_meeting(&id).unwrap().recording.unwrap();
    let audio = lib.meeting_dir(&id).unwrap().join(before.path);
    std::fs::write(&audio, b"changed synthetic recording").unwrap();
    let result = f.json(&["retention", "delete-now", id.as_str(), "--yes"]);
    let recording = lib.load_meeting(&id).unwrap().recording.unwrap();
    assert_eq!(
        recording.retention_override,
        Some(broscribe_core::schema::RetentionOverride::Keep)
    );
    assert_eq!(result["retention_override"], "keep", "{result}");
    assert_eq!(result["deleted"], false);
}

#[test]
fn r43_moved_profile_can_retry_its_removals() {
    let mut f = Fixture::new();
    let id = copied_meeting(&f);
    let (_, staged) = finished_job_with_copy(&f, &id);
    let blocker = staged.parent().unwrap();
    chmod(blocker, 0);
    let refused = f.json(&[
        "retention",
        "delete-now",
        id.as_str(),
        "--dry-run",
        "--record-refusal",
    ]);
    chmod(blocker, 0o700);
    assert_eq!(refused["pending"]["preview_only"], true);

    let original = f.data_dir();
    let identity = broscribe_core::maintenance::profile_id(&original).unwrap();
    f.deps.paths = Box::new(FakePaths::new(f.tmp.path().join("moved")));
    let moved = f.data_dir();
    std::fs::create_dir_all(moved.parent().unwrap()).unwrap();
    std::fs::rename(original, &moved).unwrap();
    let feed = f.json(&["activity"]);
    assert_eq!(
        broscribe_core::maintenance::profile_id(&moved).unwrap(),
        identity
    );
    let target = format!("recording:{id}");
    let row = feed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == format!("cleanup-{target}"))
        .unwrap();
    assert!(
        row["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action["verb"] == "retry"),
        "{row}"
    );
    f.json(&["cleanup", "retry", &target]);
    assert!(
        staged.exists(),
        "retrying a preview must require confirmation"
    );
}

#[test]
fn r43_foreign_playback_row_and_stale_command_cannot_retry() {
    let mut f = Fixture::new();
    let id = copied_meeting(&f);
    let job = f.json(&["meeting", "prepare-audio", id.as_str()])["job_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let lib = f.library();
    let queue = Queue::open(lib.root()).unwrap();
    let job_id = broscribe_core::queue::JobId::parse(&job).unwrap();
    lib.write(|tx| {
        queue.set_state(
            tx,
            &job_id,
            JobState::Failed,
            Some("Synthetic failure".into()),
        )
    })
    .unwrap();
    let path = queue.job_dir(&job_id).join("job.json");
    let mut failed: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    failed["attempts"] = 3.into();
    std::fs::write(&path, serde_json::to_vec(&failed).unwrap()).unwrap();
    let retry = |f: &Fixture| {
        let feed = f.json(&["activity"]);
        let row = feed["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == job)
            .unwrap();
        row["actions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|action| action["verb"] == "retry")
            .cloned()
    };
    let command = retry(&f).unwrap();
    let args: Vec<_> = command["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();

    let original = f.data_dir();
    let original_paths = std::mem::replace(
        &mut f.deps.paths,
        Box::new(FakePaths::new(f.tmp.path().join("copy"))),
    );
    let copy = f.data_dir();
    std::fs::create_dir_all(&copy).unwrap();
    for name in [".broscribe-profile", ".broscribe-profile-location"] {
        std::fs::copy(original.join(name), copy.join(name)).unwrap();
    }
    assert!(retry(&f).is_none());
    let (code, result) = json_fail(&f, &args);
    assert_ne!(code, 0, "{result}");
    assert_eq!(result["error"]["code"], "job_other_profile");
    assert_eq!(
        queue
            .list(broscribe_core::queue::PLAYBACK_KIND)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(queue.get(&job_id).unwrap().state, JobState::Failed);

    f.deps.paths = original_paths;
    assert_eq!(f.json(&args)["job_id"], job);
    assert_eq!(queue.get(&job_id).unwrap().state, JobState::Queued);
}

#[test]
fn r43_naming_queues_each_profiles_voice_recheck() {
    let mut f = Fixture::new();
    let a = copied_meeting(&f);
    let b = f.json(&[
        "import",
        f.passage_wav("second.wav", 480.).to_str().unwrap(),
        "--handling",
        "copy",
    ]);
    let b = b["meeting_id"].as_str().unwrap();
    f.json(&["speakers", "name", a.as_str(), "S1", "Synthetic Alpha"]);
    f.deps.paths = Box::new(FakePaths::new(f.tmp.path().join("other-profile")));
    f.json(&["speakers", "name", b, "S1", "Synthetic Beta"]);
    let queue = Queue::open(f.library().root()).unwrap();
    let jobs = queue
        .list(broscribe_core::learning::REIDENTIFY_KIND)
        .unwrap();
    assert_eq!(jobs.len(), 2);
    for id in [a.as_str(), b] {
        assert!(jobs.iter().any(|job| job.input["requested_source"] == id));
    }
}

#[test]
fn r57_cli_legacy_audio_survives_delete_meeting_delete_recording_and_retention() {
    let f = Fixture::new();
    let a = copied_meeting(&f);
    let b = f.json(&[
        "import",
        f.passage_wav("second.wav", 480.).to_str().unwrap(),
        "--handling",
        "copy",
    ]);
    let b = MeetingId::parse(b["meeting_id"].as_str().unwrap()).unwrap();
    let lib = f.library();
    let audio_a = lib
        .meeting_audio_path(&lib.load_meeting(&a).unwrap())
        .unwrap()
        .unwrap();
    let audio_b = lib
        .meeting_audio_path(&lib.load_meeting(&b).unwrap())
        .unwrap()
        .unwrap();

    // Mark both meetings as pre-upgrade legacy by removing their current-version
    // library ledgers and re-running migration.
    let store = broscribe_core::ledger::Store::library(lib.root());
    std::fs::remove_file(store.file(&broscribe_core::ledger::Owner::Meeting(a.clone()))).unwrap();
    std::fs::remove_file(store.file(&broscribe_core::ledger::Owner::Meeting(b.clone()))).unwrap();
    let _ = std::fs::remove_file(lib.root().join(".ledger/.migrated"));
    lib.write(|_| Ok(())).unwrap();

    // 1. Storage rule ignores legacy recordings.
    delete_immediately(&f);
    let applied = f.json(&["retention", "apply"]);
    assert_eq!(applied["recordings"], 0, "{applied}");
    assert!(audio_a.is_file() && audio_b.is_file());

    // 2. Preview and confirm own exactly the same legacy recording decision.
    let preview = f.json(&["retention", "delete-now", b.as_str(), "--dry-run"]);
    assert_eq!(preview["verdict"], "delete", "{preview}");
    assert_eq!(preview["reason"], "override", "{preview}");
    assert_eq!(preview["audio_stays"], true, "{preview}");
    assert!(
        preview["left_in_place"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| {
                entry["reason"] == "legacy_audio" && entry["path"] == audio_b.to_str().unwrap()
            }),
        "{preview}"
    );
    let (code, stdout, stderr) = f.run(&[
        "retention",
        "delete-now",
        b.as_str(),
        "--yes",
        "--expected-recording",
        preview["recording_fence"].as_str().unwrap(),
    ]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains(broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE),
        "stdout: {stdout}"
    );
    assert!(
        !stdout.contains(broscribe_core::retention::RETAINED_RECORDING_SAVED),
        "stdout: {stdout}"
    );
    assert!(audio_b.is_file());

    // 3. Delete meeting on legacy meeting removes metadata & index row, keeps audio,
    //    prints legacy message, and does not reappear after index rebuild.
    let (code, stdout, stderr) = f.run(&["delete", a.as_str(), "--yes"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.contains(broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE),
        "stdout: {stdout}"
    );
    assert!(audio_a.is_file());
    assert!(!lib.meeting_exists(&a).unwrap());
    let rebuilt = f.json(&["index", "rebuild"]);
    assert_eq!(rebuilt["meetings"], 1, "{rebuilt}");
    assert!(!lib.meeting_exists(&a).unwrap());

    let check = f.json(&["library", "check"]);
    assert_eq!(check["lifecycle"]["unpublished_meetings"], 0, "{check}");
    let doctor = f.json(&["doctor"]);
    assert_eq!(
        doctor["library_check"]["lifecycle"]["unpublished_meetings"], 0,
        "{doctor}"
    );
}

#[test]
fn r91_delete_recording_refused_while_queued_and_deletes_when_idle() {
    for kept in [false, true] {
        let f = Fixture::new();
        let id = copied_meeting(&f);
        if kept {
            f.json(&["retention", "keep", id.as_str()]);
        }
        f.json(&["reprocess", id.as_str(), "--queue"]);
        let lib = f.library();
        let audio = lib
            .meeting_audio_path(&lib.load_meeting(&id).unwrap())
            .unwrap()
            .unwrap();
        let advice = "BroScribe is still using this recording. Delete it after the job finishes.";
        let (code, out, err) = f.run(&["retention", "delete-now", id.as_str(), "--yes"]);
        assert_ne!(code, 0, "kept={kept}: {out}{err}");
        assert!(err.contains(advice), "kept={kept}: {err}");
        let (code, out, err) = f.run(&["retention", "delete-now", id.as_str(), "--dry-run"]);
        assert_eq!(code, 0, "kept={kept}: {out}{err}");
        assert!(out.contains(advice), "kept={kept}: {out}");
        assert!(
            !out.contains("--yes") && !out.contains("cleanup dismiss"),
            "kept={kept}: {out}"
        );
        let preview = f.json(&[
            "retention",
            "delete-now",
            id.as_str(),
            "--dry-run",
            "--record-refusal",
        ]);
        assert_eq!(preview["delete_blocked"], advice, "kept={kept}: {preview}");
        assert!(
            !lib.root()
                .join(broscribe_core::cleanup::PENDING_FILE)
                .exists(),
            "kept={kept}: nothing must be saved"
        );
        assert!(audio.is_file());

        f.json(&["queue", "work"]);
        let ready = f.json(&["retention", "delete-now", id.as_str(), "--dry-run"]);
        assert!(ready["delete_blocked"].is_null(), "kept={kept}: {ready}");
        f.json(&[
            "retention",
            "delete-now",
            id.as_str(),
            "--yes",
            "--expected-recording",
            ready["recording_fence"].as_str().unwrap(),
        ]);
        assert!(!audio.is_file(), "kept={kept}: must delete once idle");
    }
}

#[test]
fn r86_recording_with_failed_transcription_refuses_deletion() {
    use broscribe_core::schema::ProcessingStatus;

    let f = Fixture::new();
    let id = copied_meeting(&f);
    f.json(&["retention", "keep", id.as_str()]);
    let lib = f.library();
    let audio = lib
        .meeting_audio_path(&lib.load_meeting(&id).unwrap())
        .unwrap()
        .unwrap();
    let set_status = |status| {
        lib.write(|tx| {
            tx.update_meeting(&id, |m| {
                m.processing.status = status;
                Ok(())
            })
        })
        .unwrap();
    };
    set_status(ProcessingStatus::Failed);

    let advice = "Transcription failed for this recording, so it can’t be deleted now. Retry transcription, then delete it after it finishes.";
    let (code, out, err) = f.run(&["retention", "delete-now", id.as_str(), "--yes"]);
    assert_ne!(code, 0, "{out}{err}");
    assert!(err.contains(advice), "{err}");

    let (code, out, err) = f.run(&["retention", "delete-now", id.as_str(), "--dry-run"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(out.contains(advice), "{out}");
    assert!(
        !out.contains("Try again")
            && !out.contains("--yes")
            && !out.contains("Keep this recording"),
        "{out}"
    );

    let preview = f.json(&[
        "retention",
        "delete-now",
        id.as_str(),
        "--dry-run",
        "--record-refusal",
    ]);
    assert_eq!(preview["transcription_failed"], true, "{preview}");
    assert_eq!(preview["delete_blocked"], advice, "{preview}");
    assert!(
        !lib.root()
            .join(broscribe_core::cleanup::PENDING_FILE)
            .exists()
    );
    assert!(audio.is_file());

    // Not transcribed yet (no live job) is refused too.
    set_status(ProcessingStatus::Queued);
    let (code, out, err) = f.run(&["retention", "delete-now", id.as_str(), "--yes"]);
    assert_ne!(code, 0, "{out}{err}");
    assert!(
        err.contains(
            "This recording hasn’t been transcribed yet. Delete it after transcription finishes."
        ),
        "{err}"
    );
    assert!(
        !lib.root()
            .join(broscribe_core::cleanup::PENDING_FILE)
            .exists()
    );

    // Retrying transcription lets a fresh Delete recording remove the audio.
    f.json(&["reprocess", id.as_str()]);
    f.json(&["retention", "delete-now", id.as_str(), "--yes"]);
    assert!(!audio.is_file());
}

#[test]
fn r86_delete_now_preview_reports_recording_outcome() {
    use broscribe_core::lifecycle::{RECORD_MEETING_ID_FILE, journal_root};
    use broscribe_core::queue::{Queue, RECORD_FINAL_KIND};
    use broscribe_core::schema::{RecordingState, Source};
    use broscribe_platform::fakes::FakeProcessProbe;

    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let folder = lib.meeting_dir(&id).unwrap();
    let audio = lib
        .meeting_audio_path(&lib.load_meeting(&id).unwrap())
        .unwrap()
        .unwrap();
    let queue = Queue::open(lib.root()).unwrap();
    let session = "r86-failed-final-save";
    let journal = journal_root(&f.data_dir()).join(session);
    let job = lib
        .write(|tx| {
            let mut m = tx.load_meeting(&id)?;
            m.source = Source::Recording;
            m.source_id = Some(format!("recording:{session}"));
            m.title = Some("Restored title".into());
            tx.save_meeting(&m)?;
            queue.enqueue(
                tx,
                RECORD_FINAL_KIND,
                session,
                serde_json::json!({"session_id": session, "journal_dir": journal}),
            )
        })
        .unwrap();
    let lease = queue
        .claim(&lib, &job, &FakeProcessProbe::new(100))
        .unwrap()
        .unwrap();
    std::fs::write(lease.job_dir().join(RECORD_MEETING_ID_FILE), id.as_str()).unwrap();
    lease
        .fail_terminal(&lib, "synthetic final save failure")
        .unwrap();
    lease.release(&lib).unwrap();

    let backup = f.tmp.path().join("folder-backup");
    std::fs::create_dir_all(&backup).unwrap();
    for entry in std::fs::read_dir(&folder).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), backup.join(entry.file_name())).unwrap();
    }

    // Missing primary with failed final save -> already_absent.
    std::fs::remove_file(&audio).unwrap();
    lib.write(|tx| {
        tx.update_meeting(&id, |m| {
            m.recording.as_mut().unwrap().state = RecordingState::Missing;
            Ok(())
        })
    })
    .unwrap();
    let missing_plan = f.json(&["retention", "delete-now", id.as_str(), "--dry-run"]);
    assert_eq!(
        missing_plan["recording_outcome"], "already_absent",
        "{missing_plan}"
    );

    // Restoring the folder brings back the owned primary -> removed.
    std::fs::rename(&folder, f.tmp.path().join("before-restore")).unwrap();
    std::fs::rename(&backup, &folder).unwrap();
    let restored_plan = f.json(&["retention", "delete-now", id.as_str(), "--dry-run"]);
    assert_eq!(
        restored_plan["recording_outcome"], "removed",
        "{restored_plan}"
    );
    assert_eq!(
        restored_plan["meeting_title"], "Restored title",
        "{restored_plan}"
    );
    assert!(
        restored_plan["meeting_started_at"].is_string(),
        "{restored_plan}"
    );

    // Editing the primary leaves it in place -> left_in_place.
    std::fs::write(&audio, b"edited by user").unwrap();
    let edited_plan = f.json(&["retention", "delete-now", id.as_str(), "--dry-run"]);
    assert_eq!(
        edited_plan["recording_outcome"], "left_in_place",
        "{edited_plan}"
    );
    assert_eq!(edited_plan["audio_stays"], true, "{edited_plan}");
}

#[test]
fn r87_recording_with_done_job_fresh_lease_and_exited_worker_refuses_deletion() {
    use broscribe_core::queue::{JobState, Queue};
    use broscribe_core::schema::RetentionOverride;
    use broscribe_platform::fakes::FakeProcessProbe;

    for preview_only in [true, false] {
        let f = Fixture::new();
        let source = f.wav("kept-crash.wav");
        let imported = f.json(&["import", source.to_str().unwrap(), "--handling", "move"]);
        let id = MeetingId::parse(imported["meeting_id"].as_str().unwrap()).unwrap();
        let lib = f.library();
        let audio = lib
            .meeting_audio_path(&lib.load_meeting(&id).unwrap())
            .unwrap()
            .unwrap();
        f.json(&["retention", "keep", id.as_str()]);
        f.json(&["reprocess", id.as_str(), "--queue"]);

        let q = Queue::open(lib.root()).unwrap();
        let job = q
            .list("reprocess")
            .unwrap()
            .into_iter()
            .find(|job| job.state == JobState::Queued)
            .unwrap()
            .id;
        let worker = FakeProcessProbe::new(21557);
        let lease = q.claim(&lib, &job, &worker).unwrap().unwrap();
        lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        drop(lease); // Worker exits before releasing its fresh lease.
        assert!(!f.deps.process.is_alive(21557));

        let expected = "BroScribe is briefly using this recording’s job folder. Try Delete recording again shortly.";
        let dry = f.json(&["retention", "delete-now", id.as_str(), "--dry-run"]);
        assert_eq!(
            dry["delete_blocked"], expected,
            "preview_only={preview_only}: {dry}"
        );

        let mut args = vec!["retention", "delete-now", id.as_str()];
        if preview_only {
            args.extend(["--dry-run", "--record-refusal"]);
        } else {
            args.push("--yes");
        }
        let (code, out, err) = f.run(&args);
        if preview_only {
            assert_eq!(code, 0, "{out}{err}");
            assert!(out.contains(expected), "{out}");
        } else {
            assert_ne!(code, 0, "{out}{err}");
            assert!(err.contains(expected), "{err}");
        }
        assert!(
            !lib.root()
                .join(broscribe_core::cleanup::PENDING_FILE)
                .exists(),
            "preview_only={preview_only} must not persist a pending entry"
        );
        assert_eq!(
            lib.load_meeting(&id)
                .unwrap()
                .recording
                .unwrap()
                .retention_override,
            Some(RetentionOverride::Keep)
        );
        assert!(audio.is_file());
    }

    // Genuine damaged-ledger refusal on a kept recording keeps its recovery path unchanged.
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    f.json(&["retention", "keep", id.as_str()]);
    let ledger = broscribe_core::ledger::Store::library(lib.root())
        .file(&broscribe_core::ledger::Owner::Meeting(id.clone()));
    std::fs::write(&ledger, b"{damaged").unwrap();
    let preview = f.json(&[
        "retention",
        "delete-now",
        id.as_str(),
        "--dry-run",
        "--record-refusal",
    ]);
    assert_eq!(preview["verdict"], "cannot_inspect", "{preview}");
    assert!(preview["delete_blocked"].is_null(), "{preview}");
    assert_eq!(preview["pending"]["preview_only"], true, "{preview}");
    assert!(
        lib.root()
            .join(broscribe_core::cleanup::PENDING_FILE)
            .exists()
    );
}

#[test]
#[cfg(unix)]
fn r89_bound_removal_commands_refuse_wrong_library_after_switch_or_symlink_redirect() {
    use broscribe_core::cleanup::{Target, pending_entry};
    use std::process::Command;

    let pasted_args = |line: &str| {
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!(r#"broscribe() {{ printf '%s\0' "$@"; }}; {line}"#))
            .output()
            .unwrap();
        assert!(output.status.success(), "{line}");
        String::from_utf8(output.stdout)
            .unwrap()
            .split_terminator('\0')
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let copy_dir = |from: &Path, to: &Path| {
        assert!(
            Command::new("cp")
                .arg("-R")
                .arg(from)
                .arg(to)
                .status()
                .unwrap()
                .success()
        );
    };
    let repoint_symlink = |link: &Path, target: &Path| {
        let tmp = link.with_file_name(".repoint-link");
        let _ = std::fs::remove_file(&tmp);
        std::os::unix::fs::symlink(target, &tmp).unwrap();
        std::fs::rename(tmp, link).unwrap();
    };
    let invoke = |f: &Fixture, args: &[String]| {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            std::iter::once("broscribe".to_owned())
                .chain(args.iter().cloned())
                .map(OsString::from)
                .collect(),
            &f.deps,
            &mut out,
            &mut err,
        );
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    };
    let run_ok = |f: &Fixture, args: &[&str]| {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let (code, out, err) = invoke(f, &owned);
        assert_eq!(code, 0, "{args:?}\n{out}\n{err}");
        out
    };

    for mode in ["default_switched", "symlink_redirected"] {
        let f = Fixture::new();
        let default_dir = resolve_paths(f.deps.paths.as_ref())
            .unwrap()
            .default_library_dir;
        let live = if mode == "symlink_redirected" {
            let real = f.tmp.path().join("live-real");
            std::fs::create_dir_all(&real).unwrap();
            std::fs::create_dir_all(default_dir.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&real, &default_dir).unwrap();
            real
        } else {
            default_dir.clone()
        };
        let backup = f.tmp.path().join("backup-library");

        let imported: Value = serde_json::from_str(&run_ok(
            &f,
            &[
                "--json",
                "import",
                f.wav("r89.wav").to_str().unwrap(),
                "--handling",
                "copy",
            ],
        ))
        .unwrap();
        let id = MeetingId::parse(imported["meeting_id"].as_str().unwrap()).unwrap();
        let id_str = id.as_str();
        let target = Target::Recording(id.clone());
        let lib_live = Library::open_existing(&live).unwrap();
        let live_wav = lib_live
            .meeting_audio_path(&lib_live.load_meeting(&id).unwrap())
            .unwrap()
            .unwrap();
        let rel_wav = live_wav.strip_prefix(&live).unwrap().to_path_buf();

        // Capture confirm commands (recording + meeting) while idle on live.
        let rec_preview = run_ok(&f, &["retention", "delete-now", id_str, "--dry-run"]);
        let rec_confirm = rec_preview
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("broscribe ") && line.contains("--expected-recording"))
            .unwrap()
            .to_owned();
        let mtg_preview = run_ok(&f, &["delete", id_str, "--dry-run"]);
        let mtg_confirm = mtg_preview
            .lines()
            .find_map(|line| line.strip_prefix("Review this plan before confirming with "))
            .unwrap()
            .strip_suffix('.')
            .unwrap()
            .to_owned();
        assert!(!rec_confirm.contains("--library "), "{mode}: {rec_confirm}");
        assert!(!mtg_confirm.contains("--library "), "{mode}: {mtg_confirm}");

        // Create a genuine blocked pending recording removal (unreadable primary WAV under
        // DeleteImmediately) so Dismiss and Try again commands are printed.
        chmod(&live_wav, 0o000);
        run_ok(&f, &["retention", "policy", "processed", "--yes"]);
        run_ok(&f, &["retention", "apply"]);
        chmod(&live_wav, 0o644);
        assert!(pending_entry(&live, &target).unwrap().is_some());

        let cleanup_list = run_ok(&f, &["cleanup", "list"]);
        let list_cancel = cleanup_list
            .lines()
            .find_map(|line| line.strip_prefix("Dismiss with "))
            .unwrap()
            .strip_suffix('.')
            .unwrap()
            .to_owned();
        let activity_ready = run_ok(&f, &["activity"]);
        let activity_cancel = activity_ready
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("broscribe ") && line.contains("cleanup dismiss "))
            .unwrap()
            .to_owned();
        let activity_retry = activity_ready
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("broscribe ") && line.contains("cleanup retry "))
            .unwrap()
            .to_owned();
        for cmd in [&list_cancel, &activity_cancel, &activity_retry] {
            assert!(!cmd.contains("--library "), "{mode}: {cmd}");
        }

        // Also capture an explicit symlink selector's printed commands and verify
        // they print the resolved canonical path (not the symlink spelling).
        let alias = f.tmp.path().join("Latest backup");
        std::os::unix::fs::symlink(&live, &alias).unwrap();
        let canonical_live =
            broscribe_platform::plain_verbatim(&broscribe_platform::stable_path(&live));
        let alias_activity = run_ok(&f, &["--library", alias.to_str().unwrap(), "activity"]);
        let alias_retry_line = alias_activity
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("broscribe ") && line.contains("cleanup retry "))
            .unwrap()
            .to_owned();
        let alias_cancel_line = alias_activity
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("broscribe ") && line.contains("cleanup dismiss "))
            .unwrap()
            .to_owned();
        for line in [&alias_retry_line, &alias_cancel_line] {
            let parsed = pasted_args(line);
            assert_eq!(
                parsed.first().map(String::as_str),
                Some("--library"),
                "{line}"
            );
            assert_eq!(
                parsed.get(1).map(Path::new),
                Some(canonical_live.as_path()),
                "explicit selector must print canonical path: {line}"
            );
        }

        // Copy the whole library to `backup`, then switch/repoint to `backup`.
        copy_dir(&live, &backup);
        let backup_wav = backup.join(&rel_wav);
        assert!(live_wav.is_file() && backup_wav.is_file());
        assert!(pending_entry(&backup, &target).unwrap().is_some());

        if mode == "default_switched" {
            Config::update(&f.data_dir(), |c| Ok(c.library.replace(backup.clone()))).unwrap();
        } else {
            repoint_symlink(&default_dir, &backup);
        }
        repoint_symlink(&alias, &backup);

        // Every pasted command (dismiss, retry, confirm) must refuse and leave both libraries untouched.
        for (label, line) in [
            ("cleanup list dismiss", &list_cancel),
            ("activity dismiss", &activity_cancel),
            ("activity retry", &activity_retry),
            ("recording confirm", &rec_confirm),
            ("meeting confirm", &mtg_confirm),
        ] {
            let args = pasted_args(line);
            let (code, out, err) = invoke(&f, &args);
            assert_ne!(code, 0, "{mode} {label} must fail:\n{line}\n{out}\n{err}");
            assert!(
                err.contains("different library"),
                "{mode} {label} expected library mismatch error:\n{err}"
            );
            assert!(
                pending_entry(&live, &target).unwrap().is_some(),
                "{mode} {label} modified live pending"
            );
            assert!(
                pending_entry(&backup, &target).unwrap().is_some(),
                "{mode} {label} modified backup pending"
            );
            assert!(live_wav.is_file(), "{mode} {label} removed live WAV");
            assert!(backup_wav.is_file(), "{mode} {label} removed backup WAV");
            assert!(
                Library::open_existing(&live)
                    .unwrap()
                    .meeting_exists(&id)
                    .unwrap(),
                "{mode} {label} removed live meeting"
            );
            assert!(
                Library::open_existing(&backup)
                    .unwrap()
                    .meeting_exists(&id)
                    .unwrap(),
                "{mode} {label} removed backup meeting"
            );
        }

        // Redirecting the explicit symlink and invoking the bound command through it also refuses.
        for (label, line) in [
            ("alias retry", &alias_retry_line),
            ("alias cancel", &alias_cancel_line),
        ] {
            let mut args = pasted_args(line);
            args[1] = alias.to_string_lossy().into_owned();
            let (code, out, err) = invoke(&f, &args);
            assert_ne!(code, 0, "{mode} {label} must fail:\n{out}\n{err}");
            assert!(err.contains("different library"), "{mode} {label}: {err}");
            assert!(pending_entry(&live, &target).unwrap().is_some());
            assert!(pending_entry(&backup, &target).unwrap().is_some());
            assert!(live_wav.is_file() && backup_wav.is_file());
        }
    }
}

#[test]
#[cfg(unix)]
fn r89_relative_and_symlink_library_confirm_on_first_paste() {
    use std::path::Component;
    use std::process::Command;

    let relative_path = |from: &Path, to: &Path| {
        let from_c: Vec<_> = from.components().collect();
        let to_c: Vec<_> = to.components().collect();
        let common = from_c
            .iter()
            .zip(to_c.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let mut rel = PathBuf::new();
        for _ in common..from_c.len() {
            rel.push(Component::ParentDir);
        }
        for comp in &to_c[common..] {
            rel.push(comp);
        }
        rel
    };
    let pasted_args = |line: &str| {
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!(r#"broscribe() {{ printf '%s\0' "$@"; }}; {line}"#))
            .output()
            .unwrap();
        assert!(output.status.success(), "{line}");
        String::from_utf8(output.stdout)
            .unwrap()
            .split_terminator('\0')
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };

    for kind in ["relative", "symlink"] {
        let f = Fixture::new();
        let imported = f.json(&[
            "import",
            f.wav("first-paste.wav").to_str().unwrap(),
            "--handling",
            "copy",
        ]);
        let id = MeetingId::parse(imported["meeting_id"].as_str().unwrap()).unwrap();
        let lib = f.library();
        let wav = lib
            .meeting_audio_path(&lib.load_meeting(&id).unwrap())
            .unwrap()
            .unwrap();
        assert!(wav.is_file());

        let cwd = std::env::current_dir().unwrap();
        let alias = f.tmp.path().join("library-alias");
        std::os::unix::fs::symlink(f.lib(), &alias).unwrap();
        let selector = if kind == "relative" {
            let rel = relative_path(&cwd, &f.lib());
            assert!(!rel.is_absolute(), "{rel:?}");
            rel
        } else {
            alias
        };

        let invoke = |args: &[String]| {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run(
                std::iter::once("broscribe".to_owned())
                    .chain(args.iter().cloned())
                    .map(OsString::from)
                    .collect(),
                &f.deps,
                &mut out,
                &mut err,
            );
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        };

        let (code, preview, err) = invoke(&[
            "--library".into(),
            selector.to_string_lossy().into_owned(),
            "retention".into(),
            "delete-now".into(),
            id.as_str().into(),
            "--dry-run".into(),
        ]);
        assert_eq!(code, 0, "{kind}: {preview}{err}");
        let confirm_line = preview
            .lines()
            .map(str::trim)
            .find(|line| line.starts_with("broscribe ") && line.contains("--expected-recording"))
            .unwrap();
        let (code, out, err) = invoke(&pasted_args(confirm_line));
        assert_eq!(code, 0, "{kind}: {out}{err}");
        assert!(
            !out.contains("plan changed"),
            "{kind} gave false plan changed on first paste:\n{out}"
        );
        assert!(
            out.contains("Deleted the recording"),
            "{kind} did not delete on first paste:\n{out}"
        );
        assert!(!wav.exists(), "{kind}: WAV should be deleted");
    }
}

#[cfg(unix)]
fn r92_move_meeting_with_playback() -> (Fixture, MeetingId, PathBuf, PathBuf) {
    let f = Fixture::new();
    let source = f.wav("r92-moved.wav");
    let imported = f.json(&["import", source.to_str().unwrap(), "--handling", "move"]);
    let id = MeetingId::parse(imported["meeting_id"].as_str().unwrap()).unwrap();
    assert!(!source.exists());
    let lib = f.library();
    let wav = lib
        .meeting_audio_path(&lib.load_meeting(&id).unwrap())
        .unwrap()
        .unwrap();
    f.json(&["meeting", "prepare-audio", id.as_str()]);
    f.json(&["queue", "work"]);
    let prepared = f.json(&["meeting", "prepare-audio", id.as_str()]);
    let cache = PathBuf::from(prepared["cache"].as_str().unwrap());
    assert!(cache.is_file());
    (f, id, wav, cache)
}

#[cfg(unix)]
fn r92_fail_delete_recording(f: &Fixture, id: &MeetingId, wav: &Path) {
    let dir = wav.parent().unwrap();
    chmod(dir, 0o500);
    let _ = f.run(&["--json", "retention", "delete-now", id.as_str(), "--yes"]);
    chmod(dir, 0o700);
    let list = f.json(&["cleanup", "list"]);
    assert_eq!(list["pending"][0]["delete_now"], true, "{list}");
}

#[test]
#[cfg(unix)]
fn r92_mixed_held_job_folder_and_unreadable_playback_refuses_delete_recording() {
    use broscribe_core::queue::{JobState, Queue};
    use broscribe_platform::fakes::FakeProcessProbe;

    let (f, id, wav, cache) = r92_move_meeting_with_playback();
    f.json(&["reprocess", id.as_str(), "--queue"]);
    let lib = f.library();
    let q = Queue::open(lib.root()).unwrap();
    let job = q
        .list("reprocess")
        .unwrap()
        .into_iter()
        .find(|job| job.state == JobState::Queued)
        .unwrap()
        .id;
    let worker = FakeProcessProbe::new(21557);
    let lease = q.claim(&lib, &job, &worker).unwrap().unwrap();
    lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
    drop(lease);

    let playback_dir = cache.parent().unwrap();
    chmod(playback_dir, 0o000);
    let preview = f.json(&[
        "retention",
        "delete-now",
        id.as_str(),
        "--dry-run",
        "--record-refusal",
    ]);
    let (code, out, err) = f.run(&["--json", "retention", "delete-now", id.as_str(), "--yes"]);
    chmod(playback_dir, 0o700);

    let expected = "BroScribe is briefly using this recording’s job folder. Try Delete recording again shortly.";
    assert_eq!(preview["delete_blocked"], expected, "{preview}");
    assert_ne!(code, 0, "{out}{err}");
    assert!(
        out.contains(expected) || err.contains(expected),
        "{out}{err}"
    );
    assert!(
        !lib.root()
            .join(broscribe_core::cleanup::PENDING_FILE)
            .exists(),
        "mixed held refusal must save no pending entry"
    );
    assert!(wav.is_file());
}

#[test]
#[cfg(unix)]
fn r92_retry_after_keep_with_failed_dismissal_leaves_wav_and_clears_entry() {
    use broscribe_core::schema::RetentionOverride;

    let (f, id, wav, _cache) = r92_move_meeting_with_playback();
    let original_bytes = std::fs::read(&wav).unwrap();
    r92_fail_delete_recording(&f, &id, &wav);

    // Block pending-file replacement in library root while meeting/index writes succeed.
    let lib = f.library();
    chmod(lib.root(), 0o500);
    let (keep_code, keep_out, keep_err) = f.run(&["retention", "keep", id.as_str()]);
    chmod(lib.root(), 0o700);
    assert_ne!(keep_code, 0, "{keep_out}{keep_err}");
    assert_eq!(
        lib.load_meeting(&id)
            .unwrap()
            .recording
            .unwrap()
            .retention_override,
        Some(RetentionOverride::Keep),
        "Keep must already be saved on disk"
    );
    assert_eq!(
        f.json(&["cleanup", "list"])["pending"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let retry = f.json(&["cleanup", "retry", &format!("recording:{id}")]);
    assert_eq!(retry["state"], "kept", "{retry}");
    assert!(
        retry["message"]
            .as_str()
            .is_some_and(|m| m.contains("Delete recording")),
        "{retry}"
    );
    assert!(
        f.json(&["cleanup", "list"])["pending"]
            .as_array()
            .unwrap()
            .is_empty(),
        "stale pending entry must be cleared"
    );
    assert_eq!(std::fs::read(&wav).unwrap(), original_bytes);
    assert_eq!(
        lib.load_meeting(&id)
            .unwrap()
            .recording
            .unwrap()
            .retention_override,
        Some(RetentionOverride::Keep)
    );

    // Explicit Delete recording of an idle kept recording still works as before.
    let preview = f.json(&["retention", "delete-now", id.as_str(), "--dry-run"]);
    assert_eq!(preview["verdict"], "delete", "{preview}");
    let fence = preview["recording_fence"].as_str().unwrap();
    let deleted = f.json(&[
        "retention",
        "delete-now",
        id.as_str(),
        "--yes",
        "--expected-recording",
        fence,
    ]);
    assert_eq!(deleted["deleted"], true, "{deleted}");
    assert!(!wav.exists());
}

#[test]
#[cfg(unix)]
fn r92_retry_after_archived_primary_removes_playback_and_reports_absent_primary() {
    use broscribe_core::schema::RecordingState;

    let (f, id, wav, cache) = r92_move_meeting_with_playback();
    r92_fail_delete_recording(&f, &id, &wav);

    let archived = f.tmp.path().join("archive.wav");
    std::fs::rename(&wav, &archived).unwrap();
    assert_eq!(
        f.json(&["meeting", "check-recording", id.as_str()])["state"],
        "missing"
    );

    // When the remaining scope (playback folder) cannot be inspected, keep the pending entry.
    let playback_dir = cache.parent().unwrap();
    chmod(playback_dir, 0o000);
    let blocked = f.json(&["cleanup", "retry", &format!("recording:{id}")]);
    chmod(playback_dir, 0o700);
    assert_eq!(blocked["state"], "pending", "{blocked}");
    assert!(cache.is_file());
    assert_eq!(
        f.json(&["cleanup", "list"])["pending"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        f.library()
            .load_meeting(&id)
            .unwrap()
            .recording
            .unwrap()
            .state,
        RecordingState::Missing
    );

    // Once inspectable, retry removes owned playback, keeps the archive, and reports absent primary.
    let retry = f.json(&["cleanup", "retry", &format!("recording:{id}")]);
    assert_eq!(retry["state"], "deleted", "{retry}");
    assert_eq!(retry["recording_outcome"], "already_absent", "{retry}");
    assert!(
        retry["message"]
            .as_str()
            .is_some_and(|m| m.to_lowercase().contains("absent")),
        "{retry}"
    );
    assert!(!cache.exists(), "owned playback copy must be removed");
    assert!(archived.is_file(), "archived primary must stay untouched");
    assert!(
        f.json(&["cleanup", "list"])["pending"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        f.library()
            .load_meeting(&id)
            .unwrap()
            .recording
            .unwrap()
            .state,
        RecordingState::Deleted
    );
}

#[test]
#[cfg(unix)]
fn r92_retry_reports_kept_for_edited_primary_and_deleted_for_removed_primary() {
    use broscribe_core::schema::{RecordingState, RetentionOverride};

    // Case 1: primary edited after failed removal -> state: kept, Keep saved, playback removed.
    let (f, id, wav, cache) = r92_move_meeting_with_playback();
    r92_fail_delete_recording(&f, &id, &wav);
    let edited = b"edited synthetic audio content";
    std::fs::write(&wav, edited).unwrap();

    let retry = f.json(&["cleanup", "retry", &format!("recording:{id}")]);
    assert_eq!(retry["state"], "kept", "{retry}");
    assert_eq!(retry["recording_outcome"], "left_in_place", "{retry}");
    assert_eq!(retry["retention_override"], "keep", "{retry}");
    assert!(
        retry["left_in_place"]
            .as_array()
            .is_some_and(|items| items.iter().any(|i| i["reason"] == "changed")),
        "{retry}"
    );
    assert_eq!(std::fs::read(&wav).unwrap(), edited);
    assert!(!cache.exists(), "owned playback copy should be removed");
    let rec = f.library().load_meeting(&id).unwrap().recording.unwrap();
    assert_eq!(rec.state, RecordingState::Available);
    assert_eq!(rec.retention_override, Some(RetentionOverride::Keep));

    // Case 2 (control): primary unchanged while an unlisted secondary WAV stays -> state: deleted.
    let (f2, id2, wav2, _cache2) = r92_move_meeting_with_playback();
    let extra = wav2.with_file_name("extra-copy.wav");
    std::fs::write(&extra, b"unlisted secondary").unwrap();
    r92_fail_delete_recording(&f2, &id2, &wav2);

    let retry2 = f2.json(&["cleanup", "retry", &format!("recording:{id2}")]);
    assert_eq!(retry2["state"], "deleted", "{retry2}");
    assert!(!wav2.exists());
    assert!(extra.is_file());
    assert_eq!(
        f2.library()
            .load_meeting(&id2)
            .unwrap()
            .recording
            .unwrap()
            .state,
        RecordingState::Deleted
    );
}

#[test]
fn r93_restored_interrupted_recording_removal_has_no_waiting_label_in_cli() {
    use broscribe_core::cleanup::{self, Doubt, OTHER_PROFILE, PendingEntry, PendingItem, Target};

    let f = Fixture::new();
    let id = MeetingId::parse("m-930002").unwrap();
    let other_profile = f.tmp.path().join("other-profile");
    let lib = Library::open(f.lib())
        .unwrap()
        .with_cleanup_profile(&other_profile);
    let entry = PendingEntry {
        target: Target::Recording(id.clone()),
        title: Some("Observatory Night run of show".into()),
        items: vec![PendingItem {
            path: lib.root().join("2026/12/synthetic/audio.m4a"),
            reason: Doubt::InUse,
        }],
        advice: "Try again when it finishes.".into(),
        at: broscribe_core::schema::now(),
        profile: None,
        origin_profile: None,
        dismissed_at: None,
        identity: Default::default(),
        capture_files: None,
        delete_now: true,
        untouched: false,
        preview_only: false,
    };
    lib.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();

    let feed = f.json(&["activity"]);
    let row = feed["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == format!("cleanup-{}", entry.target.key()))
        .expect("restored activity row");
    assert_eq!(row["label"], "Recording deletion interrupted", "{row}");
    assert_eq!(row["state"], "failed", "{row}");
    let words = row["progress"]["words"].as_str().unwrap();
    assert!(words.contains(OTHER_PROFILE), "{words}");
    assert!(
        words.contains("Some items may already have been removed."),
        "{words}"
    );
    assert!(!words.to_ascii_lowercase().contains("waiting"), "{words}");

    let (code, activity_text, err) = f.run(&["activity"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        activity_text.contains("Recording deletion interrupted"),
        "{activity_text}"
    );
    assert!(
        !activity_text.to_ascii_lowercase().contains("waiting"),
        "{activity_text}"
    );

    let (code, cleanup_text, err) = f.run(&["cleanup", "list"]);
    assert_eq!(code, 0, "{err}");
    assert!(
        cleanup_text.contains("Recording deletion interrupted"),
        "{cleanup_text}"
    );
    assert!(cleanup_text.contains(OTHER_PROFILE), "{cleanup_text}");
    assert!(
        cleanup_text.contains("Some items may already have been removed."),
        "{cleanup_text}"
    );
    assert!(
        !cleanup_text.to_ascii_lowercase().contains("waiting"),
        "{cleanup_text}"
    );
}

#[test]
fn delete_dry_run_record_refusal_enforces_expect_library_fingerprint() {
    let f = Fixture::new();
    let id = copied_meeting(&f);
    let lib = f.library();
    let right_fp = broscribe_platform::library_fingerprint(lib.root());
    let other_dir = tempfile::tempdir().unwrap();
    let other_lib = broscribe_core::Library::open(other_dir.path().join("other")).unwrap();
    let wrong_fp = broscribe_platform::library_fingerprint(other_lib.root());
    assert_ne!(right_fp, wrong_fp);

    // Mismatched `--expect-library` must be refused even on `--dry-run --record-refusal`.
    let (code, out, err) = f.run(&[
        "delete",
        id.as_str(),
        "--dry-run",
        "--record-refusal",
        "--expect-library",
        &wrong_fp,
        "--json",
    ]);
    assert_ne!(code, 0, "mismatched --expect-library must fail: {out}");
    let combined = format!("{out}\n{err}");
    assert!(
        combined.contains("invalid_input") || combined.contains("different library"),
        "expected mismatched library refusal, got: {combined}"
    );

    // Matching `--expect-library` succeeds on `--dry-run --record-refusal`.
    let ok = f.json(&[
        "delete",
        id.as_str(),
        "--dry-run",
        "--record-refusal",
        "--expect-library",
        &right_fp,
    ]);
    assert!(ok["preview_confirmation"].is_string(), "{ok}");
}
