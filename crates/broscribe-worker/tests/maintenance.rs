//! Independent executable admission, using synthetic profiles and no models.
use broscribe_core::maintenance::{Mode, ModeChange, ModeLease};
use std::{
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn every_worker_command_refuses_before_config_library_or_models() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    ModeChange::acquire(&data)
        .unwrap()
        .set(Mode::Maintenance)
        .unwrap();
    std::fs::write(data.join("config.toml"), b"invalid = [config").unwrap();
    let library = tmp.path().join("must-not-open");
    for args in [
        vec!["run-one", "synthetic-job"],
        vec!["live", "synthetic-session"],
        vec!["live-speakers", "synthetic-session"],
        vec!["retention"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_broscribe-worker"))
            .arg("--library")
            .arg(&library)
            .args(args)
            .env("BROSCRIBE_DATA_DIR", &data)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains("(maintenance)"),
            "worker must report the maintenance error code, not a config/model failure"
        );
        assert!(
            output.stdout.is_empty(),
            "no misleading live model/loading event in maintenance"
        );
        assert!(!library.exists());
        assert!(!data.join("cache").exists());
    }
    assert_eq!(
        std::fs::read(data.join("config.toml")).unwrap(),
        b"invalid = [config"
    );
}

#[test]
fn published_translation_worker_repairs_with_unreadable_provider_settings() {
    use broscribe_core::Library;
    use broscribe_core::index::Index;
    use broscribe_core::queue::{Queue, TRANSLATE_KIND, translate_job_key};
    use broscribe_core::schema::{Meeting, Source, TranscriptTranslation, now};
    use broscribe_core::translation::source_fingerprint;

    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let lib = Library::open(tmp.path().join("library"))
        .unwrap()
        .with_cleanup_profile(&data);
    let queue = Queue::open(lib.root()).unwrap();
    let id = lib.new_meeting_id().unwrap();
    let mut meeting = Meeting::new(id.clone(), Source::Import, now());
    let job = lib
        .write(|tx| {
            let fingerprint = source_fingerprint(&meeting);
            let job = queue.restart_finished(
                tx,
                TRANSLATE_KIND,
                &translate_job_key(&id, "es"),
                serde_json::json!({
                    "meeting_id": id, "lang": "es", "provider": "synthetic",
                    "source_fingerprint": fingerprint,
                }),
            )?;
            let run = queue.get(&job)?.generation_run.unwrap();
            meeting
                .published_generation_runs
                .insert(job.to_string(), run);
            meeting.translations.insert(
                "es".into(),
                TranscriptTranslation {
                    target_lang: "es".into(),
                    provider: "synthetic".into(),
                    destination: None,
                    model: None,
                    translated_at: now(),
                    source_fingerprint: fingerprint,
                    segments: Vec::new(),
                },
            );
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            Ok(job)
        })
        .unwrap();
    assert!(!Index::health(lib.root()).unwrap().is_current());
    std::fs::write(data.join("config.toml"), b"[").unwrap();
    std::fs::write(data.join("models.toml"), b"[").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_broscribe-worker"))
        .arg("--library")
        .arg(lib.root())
        .args(["run-one", job.as_str()])
        .env("BROSCRIBE_DATA_DIR", &data)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let events = String::from_utf8(output.stdout).unwrap();
    assert!(events.contains("\"event\":\"job_done\""), "{events}");
    assert!(Index::health(lib.root()).unwrap().is_current());
    assert_eq!(lib.load_meeting(&id).unwrap(), meeting);
}

#[test]
fn a_batch_runs_in_one_worker_until_its_last_job() {
    use broscribe_core::Library;
    use broscribe_core::queue::{CONFIRM_KIND, Queue};

    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let lib = Library::open(tmp.path().join("library"))
        .unwrap()
        .with_cleanup_profile(&data);
    let queue = Queue::open(lib.root()).unwrap();
    // Requests for another voice model: skipped, so no model is needed.
    let ids = ["S1", "S2"].map(|speaker| {
        let input = serde_json::json!({
            "meeting_id": "m-0000a1", "speaker_id": speaker,
            "person_id": "p-0000a1", "model": "synthetic",
        });
        lib.write(|tx| queue.enqueue(tx, CONFIRM_KIND, speaker, input))
            .unwrap()
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_broscribe-worker"))
        .arg("--library")
        .arg(lib.root())
        .args(["run-one", ids[0].as_str()])
        .env(broscribe_ipc::BATCH_JOBS_ENV, ids[1].as_str())
        .env("BROSCRIBE_DATA_DIR", &data)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // The agent keeps the pipe open while the batch may go on.
    let _open = child.stdin.take();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let events = String::from_utf8(output.stdout).unwrap();
    assert_eq!(events.matches("\"job_done\"").count(), 2, "{events}");
    assert!(queue.list(CONFIRM_KIND).unwrap().is_empty());
}

#[test]
fn independently_admitted_live_child_keeps_profile_fenced_after_parent_crashes() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let library = tmp.path().join("library");
    // The parent owns the same profile, but its crash must not un-fence its worker.
    // The worker inherits this pipe directly, so killing the parent does not end stdin.
    let mut child = ChildGuard(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "live_parent_subprocess",
                "--ignored",
                "--nocapture",
            ])
            .env("WORKER_TEST_DATA", &data)
            .env("WORKER_TEST_LIBRARY", &library)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !library.join(".queue").exists() {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "live child exited before parking"
        );
        assert!(
            Instant::now() < deadline,
            "worker did not open its synthetic library"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Child::wait closes its stored stdin. Keep this writer outside Child
    // so only the explicit EOF below, not reaping the parent, ends the worker.
    let keep_input_open = child.0.stdin.take().unwrap();
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    assert!(
        ModeChange::acquire(&data).is_err(),
        "surviving child must own admission independently"
    );
    // EOF releases the parked live worker without loading models or invoking a provider.
    drop(keep_input_open);
    loop {
        if let Ok(change) = ModeChange::acquire(&data) {
            change.set(Mode::Maintenance).unwrap();
            break;
        }
        assert!(
            Instant::now() < deadline,
            "worker did not release admission after EOF"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "subprocess parent for the real orphan-worker ownership regression"]
fn live_parent_subprocess() {
    let data = std::path::PathBuf::from(std::env::var_os("WORKER_TEST_DATA").unwrap());
    let library = std::env::var_os("WORKER_TEST_LIBRARY").unwrap();
    let _admission = ModeLease::acquire(&data, ModeLease::DEFAULT_WAIT).unwrap();
    let mut worker = Command::new(env!("CARGO_BIN_EXE_broscribe-worker"))
        .arg("--library")
        .arg(library)
        .args(["live-speakers", "synthetic-session"])
        .env("BROSCRIBE_DATA_DIR", data)
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // The supervising process is deliberately killed by the outer test.
    // If the worker unexpectedly exits first, make that failure observable.
    loop {
        assert!(
            worker.try_wait().unwrap().is_none(),
            "worker exited before parent crash"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
