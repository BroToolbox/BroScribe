//! Public daemon seams, synthetic journals and fake child processes only.
use broscribe_core::{
    Result,
    process::ProcessProbe,
    queue::{JobState, Queue, RECORD_FINAL_KIND},
};
use broscribe_ipc::*;
use broscribed::{Daemon, DaemonConfig, WorkerCommand};
use std::{path::Path, sync::Arc, time::Duration};

#[path = "fixtures/live_timing_worker.rs"]
mod timing_fixture;

struct Engine;
struct Session {
    id: String,
    dir: std::path::PathBuf,
    paused: bool,
    journal: Option<broscribe_capture::journal::JournalWriter>,
}
impl CaptureEngine for Engine {
    fn start(&self, c: SessionConfig, _: CaptureOutputs) -> Result<Box<dyn SessionHandle>> {
        use broscribe_capture::journal::{JournalWriter, SessionMeta, Track};
        let mut journal = JournalWriter::create(
            &c.journal_root,
            &c.session_id,
            SessionMeta {
                library_root: Some(c.library_root.clone()),
                setup: c.setup,
                title: c.title,
                app: c.app,
                language: c.language,
                tags: c.tags,
                title_detected: c.title_detected,
                echo_handling: c.echo_handling,
                in_person_setup: c.in_person_setup,
                meeting_app_seen: false,
                pinned_mic: c.mic_device,
            },
            5.0,
            std::process::id(),
        )?;
        journal.set_started_at(c.started_at.to_utc())?;
        broscribe_core::ledger::Store::journal(&c.journal_root, &c.library_root).record(
            &broscribe_core::ledger::Owner::Session(c.session_id.clone()),
            journal.dir(),
            broscribe_core::ledger::Kind::Journal,
        )?;
        for track in Track::ALL {
            journal.begin_segment(track, 0, None, 16000, 0)?;
            journal.append(track, 0, &vec![0.1; 32000])?;
        }
        let dir = journal.dir().to_owned();
        Ok(Box::new(Session {
            id: c.session_id,
            dir,
            paused: false,
            journal: Some(journal),
        }))
    }
    fn recover_orphans(&self, _: &Path, _: &Path) -> Result<OrphanRecovery> {
        Ok(OrphanRecovery::default())
    }
}
impl SessionHandle for Session {
    fn session_id(&self) -> &str {
        &self.id
    }
    fn health(&self) -> CaptureHealth {
        CaptureHealth::starting()
    }
    fn status(&self) -> SessionStatus {
        SessionStatus {
            status: if self.paused {
                RecordingStatus::Paused
            } else {
                RecordingStatus::Recording
            },
            elapsed_s: 10.0,
            language: None,
            setup: None,
            participants: Vec::new(),
            tags: Vec::new(),
        }
    }
    fn pause(&mut self) -> Result<()> {
        self.paused = true;
        Ok(())
    }
    fn resume(&mut self) -> Result<()> {
        self.paused = false;
        Ok(())
    }
    fn set_language(&mut self, _: &str) -> Result<f64> {
        Ok(10.0)
    }
    fn bookmark(&mut self, _: Option<&str>) -> Result<f64> {
        Ok(10.0)
    }
    fn note(&mut self, _: &str) -> Result<f64> {
        Ok(10.0)
    }
    fn add_tags(&mut self, _: &[String]) -> Result<()> {
        Ok(())
    }
    fn remove_tags(&mut self, _: &[String]) -> Result<()> {
        Ok(())
    }
    fn mark_meeting_app_seen(&mut self) -> Result<()> {
        match self.journal.as_mut() {
            Some(journal) => journal.mark_meeting_app_seen(),
            None => Ok(()),
        }
    }
    fn snapshot_cutoff(&mut self) -> Result<ChunkCutoff> {
        Ok(ChunkCutoff {
            chunks: [(Track::Mic, 1), (Track::System, 2)].into(),
            recording_s: 10.0,
        })
    }
    fn participant(&mut self, _: &str, _: &str, _: bool) -> Result<()> {
        Ok(())
    }
    fn stop(mut self: Box<Self>) -> Result<StoppedSession> {
        if let Some(journal) = self.journal.take() {
            journal.finish(2_000_000_000, "user")?;
        }
        Ok(StoppedSession {
            session_id: self.id,
            journal_dir: self.dir,
        })
    }
}
struct Probe;
impl ProcessProbe for Probe {
    fn current_pid(&self) -> u32 {
        std::process::id()
    }
    fn is_alive(&self, p: u32) -> bool {
        p == std::process::id()
    }
}
/// Equivalent synthetic child commands; no external service is contacted.
fn synthetic_command(dir: &Path, name: &str, sh: &str, cmd: &str) -> WorkerCommand {
    #[cfg(unix)]
    {
        let _ = (dir, cmd);
        WorkerCommand {
            program: "/bin/sh".into(),
            prefix: vec!["-c".into(), sh.into(), name.into()],
            data_dir_override: None,
        }
    }
    #[cfg(windows)]
    {
        let _ = sh;
        let path = dir.join(format!("{name}.cmd"));
        std::fs::write(
            &path,
            format!("@echo off\r\nsetlocal DisableDelayedExpansion\r\n{cmd}\r\nexit /b 0\r\n"),
        )
        .unwrap();
        WorkerCommand::new(path)
    }
}

fn profile_library(tmp: &Path) -> broscribe_core::Library {
    broscribe_core::Library::open_existing(tmp.join("library"))
        .unwrap()
        .with_cleanup_profile(&tmp.join("data"))
        .with_playback_cache(&broscribe_platform::stable_path(&tmp.join("cache")))
}

fn daemon(tmp: &Path) -> Daemon {
    daemon_with_accessory(tmp, None)
}
fn daemon_with_accessory(tmp: &Path, accessory: Option<WorkerCommand>) -> Daemon {
    let worker = synthetic_command(tmp, "worker", "exit 1", "exit /b 1");
    daemon_with(tmp, worker, accessory)
}
fn daemon_with(tmp: &Path, worker: WorkerCommand, accessory: Option<WorkerCommand>) -> Daemon {
    let mut cfg = DaemonConfig::new(
        tmp.join("library"),
        tmp.join("data"),
        tmp.join("cache"),
        worker,
    );
    cfg.data_dir_overridden = true;
    cfg.retry_backoff = Duration::from_millis(5);
    cfg.poll_every = Duration::from_millis(5);
    cfg.accessory_cooldown = Duration::from_millis(20);
    cfg.reader_poll = Duration::from_millis(20);
    cfg.accessory = accessory;
    let admission = Arc::new(
        broscribe_core::maintenance::ModeLease::acquire(
            &cfg.data_dir,
            broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
        )
        .unwrap(),
    );
    let daemon = Daemon::new(cfg, Arc::new(Engine), Arc::new(Probe), admission).unwrap();
    daemon.set_setup_devices(
        Arc::new(broscribe_platform::devices::FakeDeviceInfo::default()),
        Arc::new(broscribe_platform::fakes::FakeMicCapture::new(16000)),
    );
    daemon.set_reader_monitor(Arc::new(
        broscribe_platform::fakes::FakeMicUsageMonitor::default(),
    ));
    // Captures are admitted once startup recovery finished.
    daemon.finish_startup();
    daemon
}
/// The session the daemon shows as recording now (empty when none).
fn current(d: &Daemon) -> String {
    d.state()
        .recording
        .map(|r| r.session_id)
        .unwrap_or_default()
}
/// "Stop and save" of the recording shown now, as every client sends it.
fn stop_active(d: &Daemon) -> Request {
    Request::new(Call::RecordStop {
        session_id: current(d),
    })
}
#[tokio::test]
async fn request_reconciliation_does_not_repeat_a_mutation() {
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let req = Request::new(Call::RecordStart(Default::default()));
    let id = req.id.clone();
    let first = d.handle(req.clone()).await;
    assert!(first.outcome.is_ok());
    assert_eq!(d.handle(req).await, first);
    let status = d
        .handle(Request::new(Call::RequestStatus { request_id: id }))
        .await;
    let state: RequestState = serde_json::from_value(status.outcome.unwrap()).unwrap();
    assert!(matches!(state, RequestState::Done { .. }));
    let provisional = d
        .handle(Request::new(Call::RecordProcessNow {
            session_id: current(&d),
        }))
        .await
        .outcome
        .unwrap();
    let queue = Queue::open(tmp.path().join("library")).unwrap();
    let job = queue
        .get(&broscribe_core::queue::JobId::parse(provisional["job_id"].as_str().unwrap()).unwrap())
        .unwrap();
    let input: RecordJobInput = serde_json::from_value(job.input).unwrap();
    assert_eq!(input.cutoff.unwrap().chunks[&Track::System], 2);
    assert!(d.state().recording.is_some());
    d.finish().await;
    assert_eq!(queue.list(RECORD_FINAL_KIND).unwrap().len(), 1);
}
#[tokio::test]
async fn crashed_worker_retries_then_fails_after_three_attempts() {
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let lib = profile_library(tmp.path());
    let q = Queue::open(lib.root()).unwrap();
    let id = lib
        .write(|tx| q.enqueue(tx, "synthetic-crash", "fixture", serde_json::json!({})))
        .unwrap();
    d.start_background();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let job = q.get(&id).unwrap();
            if job.attempts == 3 && job.state == JobState::Failed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    d.trigger_shutdown();
    d.finish().await;
    assert_eq!(q.get(&id).unwrap().attempts, 3);
}

#[tokio::test]
async fn a_recording_tells_a_voice_batch_to_end_after_the_job_that_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let line = r#"{"event":"progress","message":"stdin closed"}"#;
    let worker = synthetic_command(
        tmp.path(),
        "worker",
        &format!("cat > /dev/null; echo '{line}'"),
        &format!("findstr \"^\" > nul\r\necho {line}"),
    );
    let d = daemon_with(tmp.path(), worker, None);
    let lib = profile_library(tmp.path());
    let queue = Queue::open(lib.root()).unwrap();
    for key in ["first", "second"] {
        let input = serde_json::json!({ "meeting_id": "m-0000a1", "model": "synthetic" });
        lib.write(|tx| queue.enqueue(tx, "confirm-samples", key, input))
            .unwrap();
    }
    let mut events = d.subscribe();
    d.start_background();
    let mut closed = false;
    tokio::time::timeout(Duration::from_secs(20), async {
        while !closed {
            if let Some(Event::JobProgress(p)) = events.next().await {
                closed = p.message.is_some();
                if p.phase == "started" && d.state().recording.is_none() {
                    // The agent waits for the worker by then.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let start = Request::new(Call::RecordStart(Default::default()));
                    d.handle(start).await.outcome.unwrap();
                }
            }
        }
    })
    .await
    .expect("the worker is told");
    d.finish().await;
}

#[tokio::test]
async fn socket_subscription_replays_pending_prompts() {
    // A short folder on Unix: the agent's socket lives under the data folder.
    // Windows uses a named pipe and has no /tmp.
    #[cfg(unix)]
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    #[cfg(not(unix))]
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let prompt = d
        .ask_to_record_if_asking(RecordStartParams {
            app: Some("synthetic-app".into()),
            ..Default::default()
        })
        .unwrap();
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let listener = broscribe_platform_native::ipc::Listener::bind(&data).unwrap();
    let endpoint = listener.endpoint().clone();
    let running = tokio::spawn(broscribed::server::serve(d.clone(), listener));
    let received = tokio::task::spawn_blocking(move || {
        let client = broscribe_platform_native::ipc::Client::connect_daemon(
            &endpoint,
            Duration::from_secs(10),
        )
        .unwrap()
        .expect("the agent listens");
        let mut sub = client.subscribe().unwrap();
        assert!(matches!(sub.next_event().unwrap(), Some(Event::State(_))));
        match sub.next_event().unwrap().unwrap() {
            Event::Notification(n) => n.id,
            other => panic!("unexpected event {other:?}"),
        }
    })
    .await
    .unwrap();
    assert_eq!(received, prompt);
    d.trigger_shutdown();
    tokio::time::timeout(Duration::from_secs(10), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn kick_queue_reports_pending_ids_without_finished_jobs() {
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let lib = profile_library(tmp.path());
    let queue = Queue::open(lib.root()).unwrap();
    let (pending, done) = lib
        .write(|tx| {
            let pending = queue.enqueue(tx, "synthetic", "pending", serde_json::json!({}))?;
            let done = queue.enqueue(tx, "synthetic", "finished", serde_json::json!({}))?;
            queue.set_state(tx, &done, JobState::Done, None)?;
            Ok((pending, done))
        })
        .unwrap();
    let result = d
        .handle(Request::new(Call::KickQueue))
        .await
        .outcome
        .unwrap();
    assert_eq!(result["job_ids"], serde_json::json!([pending]));
    assert!(
        !result["job_ids"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!(done))
    );
}

/// The scheduler forwards the worker's own progress text (counts, never
/// names) to subscribers and keeps it on the run's final event; a run that
/// leaves its job unfinished on purpose (a speaker recheck continuing in
/// its next turn) ends `waiting`, never as a failure, and spends no attempt.
#[tokio::test]
async fn worker_messages_reach_subscribers_and_a_continuation_is_not_a_failure() {
    let tmp = tempfile::tempdir().unwrap();
    let script = r#"printf '%s\n' '{"event":"progress","fraction":0.5,"message":"1 of 2 meetings checked"}'"#;
    let worker = synthetic_command(
        tmp.path(),
        "worker",
        script,
        r#"echo {"event":"progress","fraction":0.5,"message":"1 of 2 meetings checked"}"#,
    );
    let d = daemon_with(tmp.path(), worker, None);
    let lib = profile_library(tmp.path());
    let queue = Queue::open(lib.root()).unwrap();
    let id = lib
        .write(|tx| queue.enqueue(tx, "synthetic", "continuing", serde_json::json!({})))
        .unwrap();
    let mut events = d.subscribe();
    d.start_background();
    let (progress, last) = tokio::time::timeout(Duration::from_secs(5), async {
        let mut seen = None;
        loop {
            let Some(Event::JobProgress(p)) = events.next().await else {
                continue;
            };
            if p.job_id != id.to_string() {
                continue;
            }
            match p.phase.as_str() {
                "progress" if p.message.is_some() => seen = Some(p),
                "waiting" => return (seen, p),
                "crashed" | "failed" => panic!("a continuation is not a failure: {p:?}"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    let progress = progress.expect("the worker's progress line");
    assert_eq!(
        (
            progress.kind.as_str(),
            progress.fraction,
            progress.message.as_deref()
        ),
        ("synthetic", Some(0.5), Some("1 of 2 meetings checked"))
    );
    assert_eq!(last.message.as_deref(), Some("1 of 2 meetings checked"));
    let job = queue.get(&id).unwrap();
    assert_eq!((job.state, job.attempts), (JobState::Queued, 0));
    d.trigger_shutdown();
    d.finish().await;
}

struct Check(std::sync::atomic::AtomicUsize);
impl broscribed::audio_check::AudioCheck for Check {
    fn run(
        &self,
        _: f64,
        _: &Path,
        _: Option<&str>,
        _: &dyn Fn() -> bool,
        _: &mut dyn FnMut(&[f32], &[f32]),
    ) -> Result<broscribe_dsp::AudioCheckReport> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(broscribe_dsp::AudioCheckReport {
            delay_ms: Some(12.5),
            leakage_db: Some(-30.0),
            correlation_peak: 0.9,
            noise_floor_dbfs: -70.0,
            recommendation: broscribe_dsp::EchoHandling::ResidueGating,
            bluetooth_call_profile: false,
        })
    }
}
#[tokio::test]
async fn audio_check_is_reconciled_and_refuses_active_recording() {
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let check = Arc::new(Check(Default::default()));
    d.set_audio_check(check.clone());
    let request = Request::new(Call::AudioCheck { seconds: 3.0 });
    assert_eq!(
        d.handle(request.clone()).await.outcome.unwrap()["delay_ms"],
        12.5
    );
    assert!(d.handle(request).await.outcome.is_ok());
    assert_eq!(check.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(
        d.handle(Request::new(Call::RecordStart(Default::default())))
            .await
            .outcome
            .is_ok()
    );
    assert_eq!(
        d.handle(Request::new(Call::AudioCheck { seconds: 3.0 }))
            .await
            .outcome
            .unwrap_err()
            .code,
        "busy"
    );
    assert_eq!(check.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    d.finish().await;
}

struct MeetingMic;
impl broscribe_platform::MicUsageMonitor for MeetingMic {
    fn mic_users(&self) -> broscribe_platform::Result<Vec<broscribe_platform::MicUser>> {
        Ok(vec![broscribe_platform::MicUser {
            pid: 12345,
            bundle_id: Some("com.microsoft.teams2".into()),
            ..Default::default()
        }])
    }
}
#[tokio::test]
async fn detection_reload_applies_config_policies_and_reports_per_app_state() {
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join("config.toml"),
        "[detect.policies]\nteams=\"ask\"\n",
    )
    .unwrap();
    std::fs::write(data.join("detect.toml"),"version=1\n[[apps]]\nid=\"synthetic\"\nname=\"Synthetic\"\nbundle_ids=[\"invalid.synthetic\"]\npolicy=\"off\"\n").unwrap();
    d.set_detector(broscribe_detect::Detector::new(
        broscribe_detect::DetectRules::builtin().unwrap(),
        Box::new(MeetingMic),
        Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
        Box::new(broscribe_detect::FakeClock::default()),
    ));
    assert!(
        d.handle(Request::new(Call::DetectReload))
            .await
            .outcome
            .is_ok()
    );
    let mut events = d.subscribe();
    d.start_background();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if matches!(events.next().await, Some(Event::Notification(_))) {
                break;
            }
        }
    })
    .await
    .unwrap();
    let status = d
        .handle(Request::new(Call::DetectStatus))
        .await
        .outcome
        .unwrap();
    let apps = status["apps"].as_array().unwrap();
    assert!(
        apps.iter()
            .any(|app| app["app_id"] == "teams" && app["state"] == "asking")
    );
    assert!(
        apps.iter()
            .any(|app| app["app_id"] == "synthetic" && app["state"] == "idle")
    );
    assert!(d.state().recording.is_none());
    d.trigger_shutdown();
    d.finish().await;
}

struct Accounts {
    reloads: std::sync::atomic::AtomicUsize,
    calls: std::sync::atomic::AtomicUsize,
}
impl broscribed::integrations::IntegrationMaintenance for Accounts {
    fn list_accounts(
        &self,
    ) -> std::result::Result<Vec<broscribe_integrations::MicrosoftAccount>, IpcError> {
        Ok(Vec::new())
    }
    fn calendar_accounts(
        &self,
    ) -> std::result::Result<Vec<broscribe_integrations::MicrosoftAccount>, IpcError> {
        Ok(Vec::new())
    }
    fn remote_authority(
        &self,
        _: &broscribe_core::calendar::AccountRef,
    ) -> std::result::Result<Option<broscribe_core::calendar::AccountAuthority>, IpcError> {
        Ok(None)
    }
    fn remote_calendar_events(
        &self,
    ) -> std::result::Result<broscribed::integrations::CalendarRead, IpcError> {
        Ok(Default::default())
    }
    fn reload(&self) -> std::result::Result<(), IpcError> {
        self.reloads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    fn keep_alive(&self) -> std::result::Result<Vec<NotificationRequest>, IpcError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(vec![NotificationRequest {
            notice: None,
            id: "integration-reauth-google".into(),
            title: "Sign-in required".into(),
            body: "Synthetic account needs sign-in".into(),
            actions: vec![NotificationButton {
                id: "open".into(),
                label: "Sign in".into(),
            }],
            meeting_id: None,
        }])
    }
    fn sync(
        &self,
        _: Option<&str>,
        _: bool,
    ) -> std::result::Result<Vec<broscribe_integrations::SyncRow>, IpcError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Vec::new())
    }
    fn native_calendar(
        &self,
        _: broscribe_platform::CalendarProvider,
        _: SystemCalendarAction,
    ) -> std::result::Result<broscribe_integrations::IntegrationStatus, IpcError> {
        Err(IpcError::new("not_configured", "synthetic maintenance"))
    }
    fn native_generation(
        &self,
        _: broscribe_platform::CalendarProvider,
    ) -> std::result::Result<Option<u64>, IpcError> {
        Err(IpcError::new("not_configured", "synthetic maintenance"))
    }
    fn calendar_generation(
        &self,
        _: broscribe_integrations::IntegrationId,
    ) -> std::result::Result<Option<u64>, IpcError> {
        Err(IpcError::new("not_configured", "synthetic maintenance"))
    }
    fn google_authority(
        &self,
    ) -> std::result::Result<Option<broscribe_core::calendar::GoogleCalendarStamp>, IpcError> {
        Err(IpcError::new("not_configured", "synthetic maintenance"))
    }
}
#[tokio::test]
async fn integration_reload_wakes_maintenance_and_forwards_reauth() {
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let accounts = Arc::new(Accounts {
        reloads: Default::default(),
        calls: Default::default(),
    });
    d.set_integrations(accounts.clone());
    let mut events = d.subscribe();
    d.start_background();
    let request = Request::new(Call::IntegrationsReload);
    assert!(d.handle(request.clone()).await.outcome.is_ok());
    assert!(d.handle(request).await.outcome.is_ok());
    assert_eq!(
        accounts.reloads.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(Event::Notification(n)) = events.next().await
                && n.id == "integration-reauth-google"
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(accounts.calls.load(std::sync::atomic::Ordering::SeqCst) > 0);
    let opened = d
        .handle(Request::new(Call::NotificationAction {
            notification_id: "integration-reauth-google".into(),
            action: "open".into(),
        }))
        .await
        .outcome
        .unwrap();
    assert_eq!(opened["integration"], "google");
    d.trigger_shutdown();
    d.finish().await;
}

#[tokio::test]
async fn shutdown_reply_has_already_closed_and_queued_capture() {
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    assert!(
        d.handle(Request::new(Call::RecordStart(Default::default())))
            .await
            .outcome
            .is_ok()
    );
    assert!(d.handle(Request::new(Call::Shutdown)).await.outcome.is_ok());
    assert!(d.state().recording.is_none());
    let queue = Queue::open(tmp.path().join("library")).unwrap();
    assert_eq!(queue.list(RECORD_FINAL_KIND).unwrap().len(), 1);
    assert_eq!(
        d.handle(Request::new(Call::RecordStart(Default::default())))
            .await
            .outcome
            .unwrap_err()
            .code,
        IpcError::SHUTTING_DOWN
    );
    d.finish().await;
}

#[tokio::test]
async fn record_helper_sample_is_private_scoped_and_refuses_active_tap() {
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let request = Request::new(Call::CaptureSample {
        session: "sample-one".into(),
        seconds: 0.1,
        purpose: "enrollment".into(),
    });
    let result = d.handle(request.clone()).await.outcome.unwrap();
    assert_eq!(d.handle(request).await.outcome.unwrap(), result);
    let path = std::path::PathBuf::from(result["path"].as_str().unwrap());
    // Unix modes; Windows keeps the files in the per-user profile ACLs.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    assert_eq!(&std::fs::read(&path).unwrap()[..4], b"RIFF");
    d.handle(Request::new(Call::CaptureSampleStop {
        session: "cancel-before-start".into(),
        discard: true,
    }))
    .await
    .outcome
    .unwrap();
    assert_eq!(
        d.handle(Request::new(Call::CaptureSample {
            session: "cancel-before-start".into(),
            seconds: 0.1,
            purpose: "try_it".into()
        }))
        .await
        .outcome
        .unwrap_err()
        .code,
        "cancelled"
    );
    let status = d
        .handle(Request::new(Call::PermissionsRequest {
            permission: "microphone".into(),
        }))
        .await
        .outcome
        .unwrap();
    assert_eq!(status["microphone"], "granted");
    d.handle(Request::new(Call::RecordStart(Default::default())))
        .await
        .outcome
        .unwrap();
    assert_eq!(
        d.handle(Request::new(Call::CaptureSample {
            session: "during-recording".into(),
            seconds: 0.1,
            purpose: "try_it".into()
        }))
        .await
        .outcome
        .unwrap_err()
        .code,
        "busy"
    );
    assert_eq!(
        d.handle(Request::new(Call::PermissionsRequest {
            permission: "system_audio".into()
        }))
        .await
        .outcome
        .unwrap_err()
        .code,
        "busy"
    );
    d.finish().await;
}

#[tokio::test]
async fn record_pending_prompts_clear_after_action_and_account_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let first = d.ask_to_record_if_asking(Default::default()).unwrap();
    assert_eq!(d.state().pending_notifications.len(), 1);
    d.handle(Request::new(Call::NotificationAction {
        notification_id: first,
        action: "ignore".into(),
    }))
    .await
    .outcome
    .unwrap();
    assert!(d.state().pending_notifications.is_empty());
    let accounts = Arc::new(Accounts {
        reloads: Default::default(),
        calls: Default::default(),
    });
    d.set_integrations(accounts);
    let mut events = d.subscribe();
    d.start_background();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if matches!(events.next().await, Some(Event::Notification(_))) {
                break;
            }
        }
    })
    .await
    .unwrap();
    let dir = broscribe_integrations::account_dir(
        &tmp.path().join("data"),
        broscribe_integrations::IntegrationId::Google,
    );
    std::fs::create_dir_all(&dir).unwrap();
    broscribe_core::fsutil::write_json_atomic(
        &dir.join("state.json"),
        &broscribe_integrations::AccountState::default(),
    )
    .unwrap();
    d.handle(Request::new(Call::IntegrationsSync {
        integration: Some("google".into()),
    }))
    .await
    .outcome
    .unwrap();
    assert!(d.state().pending_notifications.is_empty());
    d.trigger_shutdown();
    d.finish().await;
}

#[tokio::test]
async fn record_worker_consumes_actual_daemon_final_job() {
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    d.handle(Request::new(Call::RecordStart(RecordStartParams {
        setup: Some("headphones".into()),
        ..Default::default()
    })))
    .await
    .outcome
    .unwrap();
    let result = d.handle(stop_active(&d)).await.outcome.unwrap();
    let lib = profile_library(tmp.path());
    let queue = Queue::open(lib.root()).unwrap();
    let job = queue
        .get(&broscribe_core::queue::JobId::parse(result["job_id"].as_str().unwrap()).unwrap())
        .unwrap();
    assert_eq!(job.kind, RECORD_FINAL_KIND);
    let chain = broscribe_platform::DecoderChain::new(vec![Box::new(
        broscribe_platform::encoder::FakeEncodedDecoder,
    )]);
    let config = broscribe_core::config::Config::default();
    let execution = broscribe_models::ExecutionContext::new(
        Arc::new(broscribe_platform::fakes::FakeProcessTreeControl::default()),
        Arc::new(broscribe_platform::fakes::FakeTrustStore::default()),
    );
    let env = broscribe_pipeline::Env {
        lib: &lib,
        config: &config,
        decoders: &chain,
        probe: &Probe,
        progress: None,
        execution: &execution,
    };
    let options = broscribe_pipeline::worker::WorkerOptions::new(
        tmp.path().join("cache"),
        Arc::new(broscribe_platform::encoder::FakeEncoder::default()),
        tmp.path().join("data"),
        Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
        Arc::new(broscribe_platform::FakeCalendarAuthority::default()),
    );
    let summary = broscribe_pipeline::worker::work_job(
        &env,
        &broscribe_models::fakes::FakeModelProvider::default(),
        &options,
        &job.id,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(summary.done, 1);
    assert_eq!(queue.get(&job.id).unwrap().state, JobState::Done);
    assert_eq!(lib.list_meeting_dirs().unwrap().len(), 1);
    let meeting = lib
        .load_meeting_at(&lib.list_meeting_dirs().unwrap()[0])
        .unwrap();
    assert_eq!(meeting.source, broscribe_core::schema::Source::Recording);
    assert_eq!(meeting.tracks.len(), 2);
    d.finish().await;
}

#[tokio::test]
async fn record_reader_launches_accessory_restarts_after_exit_and_publishes_observations() {
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("accessory-starts");
    let accessory = synthetic_command(
        tmp.path(),
        "app",
        &format!("printf x >> '{}'", marker.display()),
        r#"<nul set /p "=x" >> "%~dp0accessory-starts""#,
    );
    let d = daemon_with_accessory(tmp.path(), Some(accessory));
    d.set_reader_monitor(Arc::new(MeetingMic));
    // A client that only looks (`daemon watch`) never stands in for the app.
    let _watcher = d.watch();
    let result = d
        .handle(Request::new(Call::RecordStart(RecordStartParams {
            app: Some("teams".into()),
            ..Default::default()
        })))
        .await
        .outcome
        .unwrap();
    let id = result["session_id"].as_str().unwrap().to_owned();
    d.start_background();
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if std::fs::metadata(&marker).is_ok_and(|m| m.len() >= 2) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let member = broscribe_readers::RosterMember {
        name: "Alex Example".into(),
        email: Some("alex@example.invalid".into()),
        is_self: false,
    };
    for (sequence, members) in [(1, vec![member]), (2, Vec::new())] {
        d.handle(Request::new(Call::ReaderEvents {
            session_id: id.clone(),
            batch: broscribe_readers::ReaderBatch {
                session_id: id.clone(),
                app: "teams".into(),
                pid: 12345,
                // The first reader incarnation this daemon issued.
                reader_generation: 1,
                call_observation: broscribe_readers::CallObservation {
                    sequence,
                    snapshot_started_at_ms: 0,
                    state: broscribe_readers::CallState::Unknown,
                    complete: false,
                },
                events: vec![broscribe_readers::ReaderEvent::Roster(
                    broscribe_readers::RosterEvent {
                        observed_s: 1.0,
                        members,
                    },
                )],
                health: Default::default(),
            },
        }))
        .await
        .outcome
        .unwrap();
    }
    let recording = d.state().recording.unwrap();
    assert_eq!(recording.observed_roster.len(), 1);
    assert!(recording.participants.is_empty());
    let saved: broscribe_readers::RosterEvent = broscribe_core::fsutil::read_json(
        &tmp.path().join("data/journal").join(id).join("roster.json"),
    )
    .unwrap();
    assert_eq!(saved.members, recording.observed_roster);
    d.trigger_shutdown();
    d.finish().await;
}

#[tokio::test]
async fn record_sample_cancel_is_scoped_and_discards_without_persisting_audio() {
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let mic = Arc::new(broscribe_platform::fakes::FakeMicCapture::new(16000));
    d.set_setup_devices(
        Arc::new(broscribe_platform::devices::FakeDeviceInfo::default()),
        mic.clone(),
    );
    let sample_daemon = d.clone();
    let sample = tokio::spawn(async move {
        sample_daemon
            .handle(Request::new(Call::CaptureSample {
                session: "active-sample".into(),
                seconds: 30.0,
                purpose: "enrollment".into(),
            }))
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while mic.started.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    d.handle(Request::new(Call::CaptureSampleStop {
        session: "other-sample".into(),
        discard: true,
    }))
    .await
    .outcome
    .unwrap();
    assert!(!sample.is_finished());
    d.handle(Request::new(Call::CaptureSampleStop {
        session: "active-sample".into(),
        discard: true,
    }))
    .await
    .outcome
    .unwrap();
    assert_eq!(sample.await.unwrap().outcome.unwrap_err().code, "cancelled");
    assert!(!tmp.path().join("cache/helper-capture").exists());
}

fn backdated_sample(root: &Path, name: &str) -> std::path::PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("sample.wav"), b"RIFF").unwrap();
    filetime::set_file_mtime(
        &dir,
        filetime::FileTime::from_system_time(
            std::time::SystemTime::now() - Duration::from_secs(3600),
        ),
    )
    .unwrap();
    dir
}

#[tokio::test]
async fn record_helper_samples_are_reclaimed_when_requester_is_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("cache/helper-capture");
    let crashed = backdated_sample(&root, "sample-crashed-app-Ab12Cd");
    let d = daemon(tmp.path());
    assert!(!crashed.exists());

    // A finished sample its requester discarded is removed with it.
    let done = d
        .handle(Request::new(Call::CaptureSample {
            session: "done:sample.one".into(),
            seconds: 0.1,
            purpose: "try_it".into(),
        }))
        .await
        .outcome
        .unwrap();
    let done = std::path::PathBuf::from(done["path"].as_str().unwrap());
    assert!(done.is_file(), "published sample must exist before discard");
    d.handle(Request::new(Call::CaptureSampleStop {
        session: "done:sample.one".into(),
        discard: true,
    }))
    .await
    .outcome
    .unwrap();
    assert!(!done.parent().unwrap().exists());

    // The sweep before admitting a capture spares the active capture's samples.
    let mic = Arc::new(broscribe_platform::fakes::FakeMicCapture::new(16000));
    d.set_setup_devices(
        Arc::new(broscribe_platform::devices::FakeDeviceInfo::default()),
        mic.clone(),
    );
    let sample_daemon = d.clone();
    let active = tokio::spawn(async move {
        sample_daemon
            .handle(Request::new(Call::CaptureSample {
                session: "active-sample".into(),
                seconds: 30.0,
                purpose: "enrollment".into(),
            }))
            .await
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        while mic.started.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let kept = backdated_sample(
        &root,
        &format!(
            "sample-Ef34Gh{}",
            broscribe_platform::paths::helper_sample_session_key("active-sample")
        ),
    );
    let gone = backdated_sample(&root, "sample-gone-Ij56Kl");
    assert_eq!(
        d.handle(Request::new(Call::CaptureSample {
            session: "second-sample".into(),
            seconds: 0.1,
            purpose: "try_it".into(),
        }))
        .await
        .outcome
        .unwrap_err()
        .code,
        "busy"
    );
    assert!(!gone.exists());
    assert!(kept.exists());
    assert!(!active.is_finished());
    d.handle(Request::new(Call::CaptureSampleStop {
        session: "active-sample".into(),
        discard: true,
    }))
    .await
    .outcome
    .unwrap();
    assert_eq!(active.await.unwrap().outcome.unwrap_err().code, "cancelled");
    d.finish().await;
}

#[derive(Default)]
struct CalendarTicks(
    std::sync::atomic::AtomicUsize,
    std::sync::Mutex<Vec<broscribe_integrations::CalendarEvent>>,
    std::sync::Mutex<
        std::collections::BTreeMap<
            broscribe_core::calendar::AccountRef,
            broscribe_core::calendar::AccountAuthority,
        >,
    >,
);
impl broscribed::integrations::IntegrationMaintenance for CalendarTicks {
    fn list_accounts(
        &self,
    ) -> std::result::Result<Vec<broscribe_integrations::MicrosoftAccount>, IpcError> {
        Ok(Vec::new())
    }
    fn calendar_accounts(
        &self,
    ) -> std::result::Result<Vec<broscribe_integrations::MicrosoftAccount>, IpcError> {
        Ok(Vec::new())
    }
    fn remote_authority(
        &self,
        account: &broscribe_core::calendar::AccountRef,
    ) -> std::result::Result<Option<broscribe_core::calendar::AccountAuthority>, IpcError> {
        Ok(self.2.lock().unwrap().get(account).cloned())
    }
    fn remote_calendar_events(
        &self,
    ) -> std::result::Result<broscribed::integrations::CalendarRead, IpcError> {
        Ok(broscribed::integrations::CalendarRead {
            cache: broscribe_integrations::CalendarCache {
                events: self.1.lock().unwrap().clone(),
            },
            incomplete: false,
            ..Default::default()
        })
    }
    fn reload(&self) -> std::result::Result<(), IpcError> {
        Ok(())
    }
    fn keep_alive(&self) -> std::result::Result<Vec<NotificationRequest>, IpcError> {
        Ok(Vec::new())
    }
    fn sync(
        &self,
        _: Option<&str>,
        _: bool,
    ) -> std::result::Result<Vec<broscribe_integrations::SyncRow>, IpcError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Vec::new())
    }
    fn native_calendar(
        &self,
        _: broscribe_platform::CalendarProvider,
        _: SystemCalendarAction,
    ) -> std::result::Result<broscribe_integrations::IntegrationStatus, IpcError> {
        Err(IpcError::new("not_configured", "synthetic maintenance"))
    }
    fn native_generation(
        &self,
        provider: broscribe_platform::CalendarProvider,
    ) -> std::result::Result<Option<u64>, IpcError> {
        Ok((provider == broscribe_platform::CalendarProvider::EventKit).then_some(7))
    }
    /// Synthetic EventKit authority; Google answers only its account/selection pair
    /// below and Microsoft remains account-qualified.
    fn calendar_generation(
        &self,
        id: broscribe_integrations::IntegrationId,
    ) -> std::result::Result<Option<u64>, IpcError> {
        Ok((id == broscribe_integrations::IntegrationId::SystemCalendar).then_some(7))
    }
    fn google_authority(
        &self,
    ) -> std::result::Result<Option<broscribe_core::calendar::GoogleCalendarStamp>, IpcError> {
        Ok(Some(GOOGLE_STAMP))
    }
}

/// The live Google account and calendar-selection generations of [`CalendarTicks`].
const GOOGLE_STAMP: broscribe_core::calendar::GoogleCalendarStamp =
    broscribe_core::calendar::GoogleCalendarStamp {
        generation: 7,
        selection_generation: 11,
    };

/// The Google priors' read-only authority: exactly the account's live account and
/// calendar-selection generations through the maintenance service,
/// `{"authority": {"generation", "selection_generation"} | null}`, never logged as a
/// mutation; without maintenance it fails closed.
#[tokio::test]
async fn google_calendar_authority_reports_only_the_google_generation() {
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let err = d
        .handle(Request::new(Call::GoogleCalendarAuthority))
        .await
        .outcome
        .unwrap_err();
    assert_eq!(err.code, "not_configured");
    d.set_integrations(Arc::new(CalendarTicks::default()));
    let request = Request::new(Call::GoogleCalendarAuthority);
    assert!(!request.call.is_mutating());
    let out = d.handle(request).await.outcome.unwrap();
    assert_eq!(
        out,
        serde_json::json!({ "authority": { "generation": 7, "selection_generation": 11 } })
    );
}

/// Starts background tasks and waits for the first retention pass's orphan
/// sweep to finish and release capture admission, so an immediate
/// `RecordStart` cannot race `sweep_orphans` and see `busy`.
async fn start_background_and_wait_initial_sweep(d: &Daemon, data_dir: &Path) {
    use broscribe_core::lifecycle::{discard_intent_path, journal_root};
    // The first retention pass reserves capture admission during orphan
    // recovery. It publishes journal issues after releasing that admission.
    // Add this fixture after startup so only the background sweep can see it.
    let session = "s-20260101-000003-abcd";
    let intent = discard_intent_path(&journal_root(data_dir), session).unwrap();
    std::fs::create_dir_all(intent.parent().unwrap()).unwrap();
    std::fs::write(&intent, b"invalid discard intent").unwrap();
    d.start_background();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !d
            .state()
            .journal_issues
            .iter()
            .any(|issue| issue.session_id == session)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("initial retention sweep completed");
    let _ = std::fs::remove_file(&intent);
}

#[tokio::test]
async fn record_start_kicks_stale_calendar_maintenance_and_snapshots_only_signed_in_caches() {
    use broscribe_integrations::{
        AccountState, AccountStatus, CalendarCache, CalendarEvent, IntegrationId,
    };
    use std::sync::atomic::Ordering;
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join("data")).unwrap();
    std::fs::write(
        tmp.path().join("data/config.toml"),
        "[integration.google]\nclient_id=\"synthetic-google-client\"\n",
    )
    .unwrap();
    let d = daemon(tmp.path());
    let now = chrono::Utc::now();
    for id in IntegrationId::ALL {
        let dir = broscribe_integrations::account_dir(&tmp.path().join("data"), id);
        std::fs::create_dir_all(&dir).unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &dir.join("state.json"),
            &AccountState {
                generation: GOOGLE_STAMP.generation,
                selection_generation: if id == IntegrationId::Google {
                    GOOGLE_STAMP.selection_generation
                } else {
                    0
                },
                client_id: (id == IntegrationId::Google).then(|| "synthetic-google-client".into()),
                status: if id == IntegrationId::Google {
                    AccountStatus::Active
                } else {
                    AccountStatus::SignedOut
                },
                ..Default::default()
            },
        )
        .unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &dir.join("calendar.json"),
            &CalendarCache {
                events: vec![CalendarEvent {
                    id: format!("synthetic-{}", id.as_str()),
                    integration: id,
                    title: Some("Synthetic planning".into()),
                    start: now,
                    end: now + chrono::Duration::hours(1),
                    join_links: Vec::new(),
                    app: None,
                    attendees: Vec::new(),
                    // Stamped as each provider's sync stamps them: native events with
                    // their opt-in generation, Google with its account/selection pair.
                    account_generation: (id == IntegrationId::SystemCalendar).then_some(7),
                    remote: None,
                    google: (id == IntegrationId::Google).then_some(GOOGLE_STAMP),
                    ical_uid: None,
                    series_id: None,
                    occurrence_id: None,
                }],
            },
        )
        .unwrap();
    }
    let ticks = Arc::new(CalendarTicks::default());
    d.set_integrations(ticks.clone());
    start_background_and_wait_initial_sweep(&d, &tmp.path().join("data")).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while ticks.0.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("initial calendar tick completed");
    let initial = ticks.0.load(Ordering::SeqCst);
    let result = d
        .handle(Request::new(Call::RecordStart(RecordStartParams {
            setup: Some("headphones".into()),
            ..Default::default()
        })))
        .await
        .outcome
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while ticks.0.load(Ordering::SeqCst) <= initial {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let journal = tmp
        .path()
        .join("data/journal")
        .join(result["session_id"].as_str().unwrap());
    let cache: CalendarCache =
        broscribe_core::fsutil::read_json(&journal.join("calendar.json")).unwrap();
    assert_eq!(cache.events.len(), 1);
    assert_eq!(cache.events[0].integration, IntegrationId::Google);
    assert_eq!(cache.events[0].title.as_deref(), Some("Synthetic planning"));
    assert_eq!(
        broscribe_capture::journal::load_manifest(&journal)
            .unwrap()
            .meta
            .setup
            .as_deref(),
        Some("headphones")
    );
    d.trigger_shutdown();
    d.finish().await;
}

#[tokio::test]
async fn recording_snapshot_revokes_only_the_target_account_and_keeps_native_google_and_other_account()
 {
    use broscribe_core::calendar::{
        AccountAuthority, AccountId, AccountRef, CalendarTarget, RemoteCalendarStamp,
        RemoteIntegration,
    };
    use broscribe_integrations::{
        AccountState, AccountStatus, CalendarCache, CalendarEvent, IntegrationId,
    };
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let now = chrono::Utc::now();
    let ticks = Arc::new(CalendarTicks::default());
    let account = |handle: &str| AccountRef {
        integration: RemoteIntegration::MicrosoftGraph,
        account_id: AccountId::parse(handle).unwrap(),
    };
    let a = account("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let b = account("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let target = CalendarTarget::Own {
        calendar_id: "same-id".into(),
    };
    let event = |id: &str, integration, remote| CalendarEvent {
        id: id.into(),
        integration,
        title: Some("Synthetic meeting".into()),
        start: now,
        end: now + chrono::Duration::hours(1),
        join_links: Vec::new(),
        app: None,
        attendees: Vec::new(),
        // Native caches are stamped with their opt-in generation, Google with its
        // account/selection pair; Microsoft events carry their account stamp instead.
        account_generation: (integration == IntegrationId::SystemCalendar).then_some(7),
        remote,
        google: (integration == IntegrationId::Google).then_some(GOOGLE_STAMP),
        ical_uid: None,
        series_id: None,
        occurrence_id: None,
    };
    for (id, integration) in [
        ("google", IntegrationId::Google),
        ("native", IntegrationId::SystemCalendar),
    ] {
        let dir = broscribe_integrations::account_dir(&tmp.path().join("data"), integration);
        std::fs::create_dir_all(&dir).unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &dir.join("state.json"),
            &AccountState {
                generation: 7,
                selection_generation: if integration == IntegrationId::Google {
                    GOOGLE_STAMP.selection_generation
                } else {
                    0
                },
                status: AccountStatus::Active,
                client_id: (integration == IntegrationId::Google)
                    .then(|| "synthetic-google-client".into()),
                ..Default::default()
            },
        )
        .unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &dir.join("calendar.json"),
            &CalendarCache {
                events: vec![event(id, integration, None)],
            },
        )
        .unwrap();
    }
    std::fs::write(
        tmp.path().join("data/config.toml"),
        "[integration.google]\nclient_id=\"synthetic-google-client\"\n",
    )
    .unwrap();
    for (id, account) in [("account-a", a.clone()), ("account-b", b.clone())] {
        ticks.2.lock().unwrap().insert(
            account.clone(),
            AccountAuthority {
                account: account.clone(),
                generation: 7,
                selection_generation: 11,
                selected_calendars: vec![target.clone()],
            },
        );
        ticks.1.lock().unwrap().push(event(
            id,
            IntegrationId::MicrosoftGraph,
            Some(RemoteCalendarStamp {
                account,
                generation: 7,
                selection_generation: 11,
                target: target.clone(),
            }),
        ));
    }
    d.set_integrations(ticks.clone());
    start_background_and_wait_initial_sweep(&d, &tmp.path().join("data")).await;
    let started = d
        .handle(Request::new(Call::RecordStart(Default::default())))
        .await
        .outcome
        .unwrap();
    let journal = tmp
        .path()
        .join("data/journal")
        .join(started["session_id"].as_str().unwrap());
    let ids = || {
        let Ok(cache) =
            broscribe_core::fsutil::read_json::<CalendarCache>(&journal.join("calendar.json"))
        else {
            return Vec::new();
        };
        let mut ids = cache
            .events
            .into_iter()
            .map(|event| event.id)
            .collect::<Vec<_>>();
        ids.sort();
        ids
    };
    eventually("all independent calendar contexts", || {
        ids() == ["account-a", "account-b", "google", "native"]
    })
    .await;
    ticks.2.lock().unwrap().remove(&a);
    ticks.1.lock().unwrap().retain(|event| {
        event
            .remote
            .as_ref()
            .is_some_and(|stamp| stamp.account != a)
    });
    d.handle(Request::new(Call::IntegrationsReload))
        .await
        .outcome
        .unwrap();
    eventually("only A removed", || {
        ids() == ["account-b", "google", "native"]
    })
    .await;
    let live_b = d
        .handle(Request::new(Call::MicrosoftCalendarAuthority {
            account: b.clone(),
        }))
        .await
        .outcome
        .unwrap();
    assert_eq!(
        live_b["authority"]["account"]["account_id"],
        b.account_id.as_str()
    );
    assert_eq!(live_b["authority"]["generation"], 7);
    let live_a = d
        .handle(Request::new(Call::MicrosoftCalendarAuthority {
            account: a,
        }))
        .await
        .outcome
        .unwrap();
    assert!(live_a["authority"].is_null());
    assert!(d.state().recording.is_some());
    d.handle(stop_active(&d)).await.outcome.unwrap();
    d.finish().await;
}

type CalendarPause =
    std::sync::Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>;

/// Hold a prompt or a permission read while the test changes calendar access.
#[derive(Default)]
struct SlowPrompt {
    fake: broscribe_platform::FakeSystemCalendar,
    prompt: CalendarPause,
    permission_read: CalendarPause,
}
impl broscribe_platform::SystemCalendar for SlowPrompt {
    fn authorization(&self) -> Result<broscribe_platform::CalendarAuthorization> {
        let observed = self.fake.authorization()?;
        let pause = self.permission_read.lock().unwrap().take();
        if let Some((started, resume)) = pause {
            started.send(()).unwrap();
            resume.recv_timeout(Duration::from_secs(10)).unwrap();
        }
        Ok(observed)
    }
    fn request_access(&self) -> Result<broscribe_platform::CalendarAuthorization> {
        let prompt = self.prompt.lock().unwrap().take();
        if let Some((shown, answered)) = prompt {
            shown.send(()).unwrap();
            answered.recv().unwrap();
        }
        self.fake.request_access()
    }
    fn calendars(&self) -> Result<Vec<broscribe_platform::SystemCalendarInfo>> {
        self.fake.calendars()
    }
    fn events(
        &self,
        from_s: i64,
        to_s: i64,
        calendar_ids: &[String],
    ) -> Result<Vec<broscribe_platform::SystemCalendarEvent>> {
        self.fake.events(from_s, to_s, calendar_ids)
    }
}

#[test]
fn a_late_denial_cannot_delay_the_first_calendar_sync_after_reload() {
    use broscribe_integrations::{AccountState, AccountStatus, Capability, IntegrationId};
    use broscribe_platform::CalendarAuthorization;
    use broscribed::integrations::{AccountMaintenance, IntegrationMaintenance};

    let tmp = tempfile::tempdir().unwrap();
    let dir = broscribe_integrations::account_dir(tmp.path(), IntegrationId::SystemCalendar);
    std::fs::create_dir_all(&dir).unwrap();
    // Permission was revoked and the old copy was already fenced. Re-granting
    // access keeps this generation, so a stale cooldown would suppress the read.
    let mut state = AccountState {
        status: AccountStatus::Active,
        generation: 2,
        native_calendar_ids: vec!["synthetic-work".into()],
        ..Default::default()
    };
    state.capabilities.calendar = Capability::Denied;
    broscribe_core::fsutil::write_json_atomic(&dir.join("state.json"), &state).unwrap();
    let calendar = Arc::new(SlowPrompt::default());
    *calendar.fake.authorization.lock().unwrap() = CalendarAuthorization::Denied;
    let accounts = AccountMaintenance::new(
        tmp.path().to_owned(),
        Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
        Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
    )
    .with_system_calendar(calendar.clone());
    accounts.reload().unwrap();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    *calendar.permission_read.lock().unwrap() = Some((started_tx, resume_rx));
    std::thread::scope(|scope| {
        let old = scope.spawn(|| accounts.sync(None, false).unwrap());
        started_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        *calendar.fake.authorization.lock().unwrap() = CalendarAuthorization::Granted;
        accounts.reload().unwrap();
        resume_tx.send(()).unwrap();
        old.join().unwrap();
    });
    assert!(!dir.join("calendar.json").exists());
    accounts.sync(None, false).unwrap();
    assert!(
        dir.join("calendar.json").is_file(),
        "the reload must trigger a fresh read"
    );
}

async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
}

#[tokio::test]
async fn record_system_calendar_prompt_never_blocks_capture_and_revocation_fences_snapshots() {
    use broscribe_integrations::{AccountStatus, CalendarCache, IntegrationStatus};
    use broscribe_platform::{CalendarAuthorization, SystemCalendarEvent, SystemCalendarInfo};
    use std::sync::atomic::Ordering;
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let events = d.subscribe();
    let (shown_tx, shown) = std::sync::mpsc::channel();
    let (answer, answered_rx) = std::sync::mpsc::channel();
    let calendar = Arc::new(SlowPrompt {
        prompt: std::sync::Mutex::new(Some((shown_tx, answered_rx))),
        ..Default::default()
    });
    *calendar.fake.request_result.lock().unwrap() = CalendarAuthorization::Granted;
    *calendar.fake.calendars.lock().unwrap() = vec![SystemCalendarInfo {
        id: "synthetic-work".into(),
        title: "Synthetic work".into(),
        source: "Synthetic".into(),
    }];
    let start = chrono::Utc::now().timestamp() + 300;
    *calendar.fake.events.lock().unwrap() = vec![SystemCalendarEvent {
        id: "synthetic-event".into(),
        calendar_id: "synthetic-work".into(),
        ical_uid: None,
        original_start_s: start,
        title: Some("Synthetic sync".into()),
        start_s: start,
        end_s: start + 1800,
        links: Vec::new(),
        attendees: Vec::new(),
    }];
    let secrets = Arc::new(broscribe_platform::fakes::FakeSecretStore::default());
    let browser = Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default());
    let accounts = Arc::new(
        broscribed::integrations::AccountMaintenance::new(
            tmp.path().join("data"),
            secrets.clone(),
            browser.clone(),
        )
        .with_system_calendar(calendar.clone()),
    );
    broscribed::integrations::IntegrationMaintenance::reload(accounts.as_ref()).unwrap();
    d.set_integrations(accounts);
    start_background_and_wait_initial_sweep(&d, &tmp.path().join("data")).await;
    let native = |action| Request::new(Call::SystemCalendar { action });
    let status =
        |value: serde_json::Value| -> IntegrationStatus { serde_json::from_value(value).unwrap() };
    let authority = || {
        let d = d.clone();
        async move {
            d.handle(Request::new(Call::SystemCalendarAuthority))
                .await
                .outcome
                .unwrap()
        }
    };

    // An explicit connect opens the macOS prompt, which the user leaves unanswered for now.
    let connect = native(SystemCalendarAction::Connect);
    let pending = tokio::spawn({
        let d = d.clone();
        let connect = connect.clone();
        async move { d.handle(connect).await }
    });
    tokio::task::spawn_blocking(move || shown.recv().unwrap())
        .await
        .unwrap();
    // The same request is reconciled, never prompted twice; another request is busy.
    assert_eq!(
        d.handle(connect.clone()).await.outcome.unwrap_err().code,
        IpcError::IN_PROGRESS
    );
    assert_eq!(
        d.handle(native(SystemCalendarAction::Connect))
            .await
            .outcome
            .unwrap_err()
            .code,
        "busy"
    );
    let read = d
        .handle(native(SystemCalendarAction::Status))
        .await
        .outcome
        .unwrap();
    assert_eq!(status(read).state.status, AccountStatus::SignedOut);
    // Capture admission is independent of the calendar prompt.
    d.handle(Request::new(Call::RecordStart(Default::default())))
        .await
        .outcome
        .unwrap();
    d.handle(stop_active(&d)).await.outcome.unwrap();
    answer.send(()).unwrap();
    let connected = pending.await.unwrap();
    let opted_in = status(connected.outcome.clone().unwrap());
    assert_eq!(opted_in.state.status, AccountStatus::Active);
    assert!(opted_in.state.native_calendar_ids.is_empty());
    assert_eq!(
        opted_in.system_calendar.unwrap().calendars[0].id,
        "synthetic-work"
    );
    assert_eq!(d.handle(connect).await, connected);
    assert_eq!(calendar.fake.access_requests.load(Ordering::SeqCst), 1);

    // Choose a calendar, read it and snapshot it into a recording.
    let configured = d
        .handle(native(SystemCalendarAction::Configure {
            calendar_ids: vec!["synthetic-work".into()],
        }))
        .await
        .outcome
        .unwrap();
    let generation = status(configured).state.generation;
    d.handle(Request::new(Call::IntegrationsSync {
        integration: Some("system-calendar".into()),
    }))
    .await
    .outcome
    .unwrap();
    assert_eq!(
        authority().await,
        serde_json::json!({ "generation": generation })
    );
    let session = d
        .handle(Request::new(Call::RecordStart(Default::default())))
        .await
        .outcome
        .unwrap();
    let snapshot = tmp
        .path()
        .join("data/journal")
        .join(session["session_id"].as_str().unwrap())
        .join("calendar.json");
    let stamps = || -> Vec<Option<u64>> {
        let cache: CalendarCache = broscribe_core::fsutil::read_json(&snapshot).unwrap();
        cache.events.iter().map(|e| e.account_generation).collect()
    };
    assert_eq!(stamps(), [Some(generation)]);

    // Revoked in System Settings: the live authority answers at once, and the next
    // snapshot leaves the cached events out without waiting for a sync.
    *calendar.fake.authorization.lock().unwrap() = CalendarAuthorization::Denied;
    assert_eq!(authority().await, serde_json::json!({ "generation": null }));
    d.handle(Request::new(Call::IntegrationsReload))
        .await
        .outcome
        .unwrap();
    eventually("revoked snapshot", || stamps().is_empty()).await;

    // The revocation fenced the opt-in durably: granting again never revives the old copy or
    // its stamp. The reload's sync reads the calendar again under the new generation, and
    // only that fresh copy reaches the recording.
    *calendar.fake.authorization.lock().unwrap() = CalendarAuthorization::Granted;
    d.handle(Request::new(Call::IntegrationsReload))
        .await
        .outcome
        .unwrap();
    eventually(
        "re-granted snapshot",
        || matches!(stamps()[..], [Some(stamp)] if stamp > generation),
    )
    .await;
    let regranted = authority().await["generation"].as_u64().unwrap();
    assert!(regranted > generation);
    assert_eq!(stamps(), [Some(regranted)]);
    let disconnected = d
        .handle(native(SystemCalendarAction::Disconnect))
        .await
        .outcome
        .unwrap();
    let disconnected = status(disconnected);
    assert_eq!(disconnected.state.status, AccountStatus::SignedOut);
    assert!(disconnected.state.generation > generation);
    assert_eq!(authority().await, serde_json::json!({ "generation": null }));
    eventually("disconnected snapshot", || stamps().is_empty()).await;

    d.handle(stop_active(&d)).await.outcome.unwrap();
    // The fixture's failing worker can post recording failures. Calendar access
    // itself never uses credentials, opens a browser, or posts a sign-in notice.
    assert!(secrets.secrets.lock().unwrap().is_empty());
    assert!(browser.opened.lock().unwrap().is_empty());
    let is_sign_in = |notice: &NotificationRequest| notice.id.starts_with("integration-reauth-");
    assert!(!d.state().pending_notifications.iter().any(is_sign_in));
    d.trigger_shutdown();
    d.finish().await;
    assert!(
        !std::iter::from_fn(|| events.try_next())
            .any(|event| { matches!(event, Event::Notification(notice) if is_sign_in(&notice)) })
    );
}

fn show_main_window_count(subscriber: &broscribed::bus::Subscriber) -> usize {
    std::iter::from_fn(|| subscriber.try_next())
        .filter(|event| matches!(event, Event::ShowMainWindow))
        .count()
}

#[tokio::test]
async fn app_show_reaches_each_subscriber_once_per_call_and_counts_them() {
    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let show = || d.handle(Request::new(Call::AppShow));
    let _watcher = d.watch();
    assert_eq!(
        show().await.outcome.unwrap(),
        serde_json::json!({ "subscribers": 0 })
    );
    let holder = d.subscribe();
    for _ in 0..2 {
        assert_eq!(
            show().await.outcome.unwrap(),
            serde_json::json!({ "subscribers": 1 })
        );
        assert_eq!(show_main_window_count(&holder), 1);
    }
    let second = d.subscribe();
    assert_eq!(
        show().await.outcome.unwrap(),
        serde_json::json!({ "subscribers": 2 })
    );
    assert_eq!(show_main_window_count(&holder), 1);
    assert_eq!(show_main_window_count(&second), 1);
    // Not remembered by request ID: every call shows the window again.
    let repeated = Request::new(Call::AppShow);
    d.handle(repeated.clone()).await.outcome.unwrap();
    d.handle(repeated).await.outcome.unwrap();
    assert_eq!(show_main_window_count(&holder), 2);
    d.finish().await;
}

/// Starts the agent with `config_toml` and reports how often the synthetic
/// accessory app was started.
async fn accessory_starts_at_login(
    config_toml: Option<&str>,
    subscribed: bool,
    expect_launch: bool,
) -> usize {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    if let Some(text) = config_toml {
        std::fs::write(data.join("config.toml"), text).unwrap();
    }
    let marker = tmp.path().join("accessory-starts");
    let accessory = synthetic_command(
        tmp.path(),
        "app",
        &format!(
            "[ \"$1\" = --library ] && [ \"$2\" = '{}' ] && [ \"$3\" = --accessory ] && [ \"$BROSCRIBE_DATA_DIR\" = '{}' ] && printf x >> '{}'",
            tmp.path().join("library").display(),
            data.display(),
            marker.display()
        ),
        r#"if "%~1"=="--library" (if "%~2"=="%~dp0library" (if "%~3"=="--accessory" (if "%BROSCRIBE_DATA_DIR%"=="%~dp0data" (<nul set /p "=x" >> "%~dp0accessory-starts") else (exit /b 9)) else (exit /b 9)) else (exit /b 9)) else (exit /b 9)"#,
    );
    let d = daemon_with_accessory(tmp.path(), Some(accessory));
    let _app = subscribed.then(|| d.subscribe());
    d.launch_at_login(&broscribed::daemon::config_or_default(&data));
    if expect_launch {
        // Wait for the started child's marker to confirm its argv/env.
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while std::fs::metadata(&marker).map_or(0, |m| m.len()) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
    }
    let attempts = d.accessory_launch_count();
    d.finish().await;
    let marker_starts = std::fs::metadata(&marker).map_or(0, |m| m.len() as usize);
    assert_eq!(
        attempts, marker_starts,
        "accessory launch attempts ({attempts}) should match marker starts ({marker_starts})"
    );
    marker_starts
}

#[tokio::test]
async fn agent_start_opens_the_menu_bar_app_once_when_open_at_login_is_on() {
    assert_eq!(accessory_starts_at_login(None, false, true).await, 1);
    assert_eq!(
        accessory_starts_at_login(Some("[app]\nopen_at_login = true\n"), false, true).await,
        1
    );
    assert_eq!(
        accessory_starts_at_login(Some("[app]\nopen_at_login = false\n"), false, false).await,
        0
    );
    // An app already attached: nothing to open.
    assert_eq!(accessory_starts_at_login(None, true, false).await, 0);
}

/// Saves and indexes one synthetic meeting in `tmp/library` whose title a
/// search for "zebra" finds.
fn indexed_meeting(tmp: &Path) -> broscribe_core::MeetingId {
    indexed_meeting_titled(tmp, "Synthetic zebra review", "zebra")
}

/// Saves and indexes one synthetic meeting titled `title` in `tmp/library`,
/// the only one a search for `word` finds.
fn indexed_meeting_titled(tmp: &Path, title: &str, word: &str) -> broscribe_core::MeetingId {
    use broscribe_core::schema::{Meeting, Source};
    let lib = broscribe_core::Library::open(tmp.join("library")).unwrap();
    let mut meeting = Meeting::new(
        lib.new_meeting_id().unwrap(),
        Source::Import,
        broscribe_core::schema::now(),
    );
    meeting.title = Some(title.into());
    lib.write(|tx| {
        tx.create_meeting_dir(&meeting)?;
        tx.save_meeting(&meeting)?;
        broscribe_core::index::Index::open(tx.root())?.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    assert_eq!(search(tmp, word), Some(vec![meeting.id.clone()]));
    meeting.id
}

/// The meetings a keyword search finds, read as the CLI and MCP read them;
/// `None` while the index cannot answer searches.
fn search(tmp: &Path, text: &str) -> Option<Vec<broscribe_core::MeetingId>> {
    use broscribe_core::index::{Index, SearchQuery};
    let index = Index::open_readonly(&tmp.join("library")).ok()?;
    let hits = index
        .search_meetings(&SearchQuery {
            text: Some(text.into()),
            ..SearchQuery::default()
        })
        .unwrap();
    Some(hits.into_iter().map(|hit| hit.meeting_id).collect())
}

/// The index state the daemon reports over `status`, which its state agrees with.
async fn index_state(d: &Daemon) -> IndexState {
    let status = d.handle(Request::new(Call::Status)).await.outcome.unwrap();
    let reported: IndexState = serde_json::from_value(status["index"].clone()).unwrap();
    assert_eq!(reported, d.state().index);
    reported
}

/// A library whose index was deleted, or recreated incomplete, before the
/// agent starts holds a saved, indexed meeting the empty pending list no
/// longer names: startup rebuilds it under the library lock before
/// reporting it current, and search finds the meeting again.
#[tokio::test]
async fn startup_rebuilds_a_missing_or_incomplete_index_before_reporting_it_current() {
    use broscribe_core::index::{Index, IndexDatabase};
    for incomplete in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let id = indexed_meeting(tmp.path());
        let root = tmp.path().join("library");
        std::fs::remove_dir_all(root.join(broscribe_core::paths::INDEX_DIR)).unwrap();
        let expected = if incomplete {
            drop(Index::open(&root).unwrap());
            IndexDatabase::Incomplete
        } else {
            IndexDatabase::Missing
        };
        let broken = Index::health(&root).unwrap();
        assert_eq!(broken.database, expected);
        assert!(
            !broken.is_current() && broken.meetings.is_empty(),
            "{broken:?}"
        );
        assert_eq!(search(tmp.path(), "zebra"), None);

        let d = daemon(tmp.path());
        assert_eq!(index_state(&d).await, IndexState::Current);
        assert_eq!(search(tmp.path(), "zebra"), Some(vec![id]));
        let healthy = Index::health(&root).unwrap();
        assert_eq!(healthy.database, IndexDatabase::Ready);
        assert!(healthy.is_current(), "{healthy:?}");
    }
}

/// After a healthy start, index maintenance reads the index on disk: an
/// index deleted, or recreated incomplete by another process's write, is
/// rebuilt so search finds the meeting again, and a save whose index
/// update never ran is re-indexed. The empty library it started with was
/// current with nothing to index.
#[tokio::test]
async fn index_maintenance_repairs_an_index_lost_after_a_healthy_start() {
    use broscribe_core::index::{Index, IndexDatabase};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("library");
    let d = daemon(tmp.path());
    assert_eq!(index_state(&d).await, IndexState::Current);
    assert!(Index::health(&root).unwrap().is_current());

    let id = indexed_meeting(tmp.path());
    d.maintain_index();
    assert_eq!(index_state(&d).await, IndexState::Current);

    let index_dir = root.join(broscribe_core::paths::INDEX_DIR);
    for recreated in [false, true] {
        std::fs::remove_dir_all(&index_dir).unwrap();
        if recreated {
            // Any write bootstraps a missing database, incomplete here.
            broscribe_core::Library::open(&root)
                .unwrap()
                .write(|_| Ok(()))
                .unwrap();
            assert_eq!(
                Index::health(&root).unwrap().database,
                IndexDatabase::Incomplete
            );
        } else {
            assert_eq!(
                Index::health(&root).unwrap().database,
                IndexDatabase::Missing
            );
        }
        assert_eq!(search(tmp.path(), "zebra"), None);

        d.maintain_index();
        assert_eq!(index_state(&d).await, IndexState::Current);
        assert_eq!(search(tmp.path(), "zebra"), Some(vec![id.clone()]));
        assert!(Index::health(&root).unwrap().is_current());
    }

    // A save whose index update never ran (a crash between the two).
    let lib = broscribe_core::Library::open(&root).unwrap();
    let mut meeting = lib.load_meeting(&id).unwrap();
    meeting.title = Some("Synthetic zebra quokka review".into());
    lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
    let pending = Index::health(&root).unwrap();
    assert_eq!(pending.database, IndexDatabase::Ready);
    assert_eq!(
        pending.meetings,
        std::collections::BTreeSet::from([id.clone()])
    );
    assert_eq!(search(tmp.path(), "quokka"), Some(Vec::new()));

    d.maintain_index();
    assert_eq!(index_state(&d).await, IndexState::Current);
    assert_eq!(search(tmp.path(), "quokka"), Some(vec![id]));
    assert!(Index::health(&root).unwrap().is_current());

    // Periodic maintenance also converts a legacy v1 f32 vector cache in place
    // without touching the index's Current status.
    use broscribe_core::index::VectorCache;
    VectorCache::seed_v1_f32_for_test(&root, &[("m", "legacy-h1", vec![1.0, 0.0, 0.0, 0.0])]);
    assert!(VectorCache::needs_f32_conversion(&root).unwrap());
    d.maintain_index();
    assert_eq!(index_state(&d).await, IndexState::Current);
    assert!(!VectorCache::needs_f32_conversion(&root).unwrap());
    let cache = VectorCache::open(&root).unwrap();
    assert_eq!(cache.schema_version().unwrap().as_deref(), Some("2"));
    assert_eq!(cache.count_non_f16().unwrap(), 0);
    assert_eq!(cache.count(Some("m")).unwrap(), 1);
}

/// A rebuild that could not read one of two meetings keeps asking for a
/// rebuild: the agent shows the index pending, never current, at every
/// maintenance pass while the file stays unreadable, the other meeting
/// answering searches all along; once the file reads again (restored as it
/// was, with no write listing it anew) the next pass indexes it and shows
/// the index current.
#[tokio::test]
async fn index_maintenance_keeps_a_meeting_a_rebuild_skipped_pending_until_it_reads() {
    use broscribe_core::index::{Index, IndexDatabase};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("library");
    let d = daemon(tmp.path());
    let kept = indexed_meeting(tmp.path());
    let broken = indexed_meeting_titled(tmp.path(), "Synthetic okapi plan", "okapi");
    d.maintain_index();
    assert_eq!(index_state(&d).await, IndexState::Current);

    let json = broscribe_core::Library::open(&root)
        .unwrap()
        .meeting_dir(&broken)
        .unwrap()
        .join(broscribe_core::paths::MEETING_JSON);
    let saved = std::fs::read(&json).unwrap();
    std::fs::write(&json, "{ not json").unwrap();
    // A lost index: each pass rebuilds it and skips the unreadable meeting.
    std::fs::remove_dir_all(root.join(broscribe_core::paths::INDEX_DIR)).unwrap();
    for _ in 0..3 {
        d.maintain_index();
        assert_eq!(index_state(&d).await, IndexState::Pending { skipped: 1 });
        let health = Index::health(&root).unwrap();
        assert_eq!(health.database, IndexDatabase::Ready);
        assert!(health.rebuild && !health.is_current(), "{health:?}");
        assert_eq!(search(tmp.path(), "zebra"), Some(vec![kept.clone()]));
        assert_eq!(search(tmp.path(), "okapi"), Some(Vec::new()));
    }

    std::fs::write(&json, &saved).unwrap();
    d.maintain_index();
    assert_eq!(index_state(&d).await, IndexState::Current);
    assert_eq!(search(tmp.path(), "okapi"), Some(vec![broken.clone()]));
    assert_eq!(search(tmp.path(), "zebra"), Some(vec![kept]));
    assert!(Index::health(&root).unwrap().is_current());

    // A listed meeting whose Markdown cannot be written is not current either,
    // also when the index has to be rebuilt.
    let lib = broscribe_core::Library::open(&root).unwrap();
    lib.write(|tx| tx.mark_meetings(&[broken])).unwrap();
    let list = root
        .join(broscribe_core::paths::INDEX_DIR)
        .join(broscribe_core::index::PENDING_REPAIR);
    let markdown = json.with_file_name(broscribe_core::paths::MEETING_MD);
    std::fs::remove_file(&markdown).unwrap();
    std::fs::create_dir(&markdown).unwrap();
    for _ in 0..2 {
        d.maintain_index();
        assert_eq!(index_state(&d).await, IndexState::Pending { skipped: 1 });
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&list).unwrap()).unwrap();
        value["rebuild"] = true.into();
        std::fs::write(&list, value.to_string()).unwrap();
    }
    std::fs::remove_dir(&markdown).unwrap();
    d.maintain_index();
    assert_eq!(index_state(&d).await, IndexState::Current);
    assert!(markdown.is_file());
}

#[tokio::test]
async fn detached_normal_daemon_owner_retains_admission_until_its_index_work_finishes() {
    use broscribe_core::maintenance::{Mode, ModeChange};
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let id = indexed_meeting(tmp.path());
    let d = daemon(tmp.path());
    let index = tmp.path().join("library/.index");
    std::fs::remove_dir_all(&index).unwrap();
    let (parked_tx, parked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let writer = tokio::task::spawn_blocking(move || {
        parked_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        d.maintain_index();
    });
    parked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let refused = ModeChange::acquire(&data).is_err();
    release_tx.send(()).unwrap();
    writer.await.unwrap();
    assert!(
        refused,
        "an actual detached library effect owner must exclude mode changes"
    );
    assert_eq!(search(tmp.path(), "zebra"), Some(vec![id]));
    ModeChange::acquire(&data)
        .unwrap()
        .set(Mode::Maintenance)
        .unwrap();
}

// ---- cold maintenance and teardown admission ----

struct ChildGuard(std::process::Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn dir_snapshot(root: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    fn visit(root: &Path, dir: &Path, out: &mut Vec<(std::path::PathBuf, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                visit(root, &path, out);
            } else {
                out.push((
                    path.strip_prefix(root).unwrap().to_owned(),
                    std::fs::read(path).unwrap(),
                ));
            }
        }
    }
    let mut out = Vec::new();
    visit(root, root, &mut out);
    out.sort();
    out
}

#[test]
fn cold_maintenance_rejects_fast_paths_without_opening_or_repairing_data() {
    use broscribe_core::maintenance::{Mode, ModeChange};
    use broscribe_platform_native::ipc::{ANSWER_TIMEOUT, CallError, Client, Endpoint};
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let library = tmp.path().join("library");
    std::fs::create_dir_all(library.join(".queue")).unwrap();
    std::fs::create_dir_all(data.join("journals/orphan")).unwrap();
    std::fs::write(data.join("config.toml"), b"invalid = [config").unwrap();
    std::fs::write(
        data.join("journals/orphan/journal.jsonl"),
        b"synthetic unfinished journal\n",
    )
    .unwrap();
    std::fs::write(library.join(".queue/pending.json"), b"synthetic queued job").unwrap();
    std::fs::write(library.join("media.wav"), b"synthetic media bytes").unwrap();
    let before = dir_snapshot(&library);
    ModeChange::acquire(&data)
        .unwrap()
        .set(Mode::Maintenance)
        .unwrap();
    let journal = std::fs::read(data.join("journals/orphan/journal.jsonl")).unwrap();
    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_broscribed"))
            .arg("--data-dir")
            .arg("data")
            .arg("--library")
            .arg("library")
            .arg("--worker")
            .arg(tmp.path().join("must-not-be-launched"))
            .env(
                "BROSCRIBE_DATA_DIR",
                tmp.path().join("wrong-inherited-profile"),
            )
            .current_dir(tmp.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let endpoint = Endpoint::new(&data);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut client = loop {
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "agent exited before serving control"
        );
        // The connect timeout also configures every RPC on this connection:
        // the same first-answer budget the CLI gives a just-started agent.
        // On a loaded hosted macOS runner a 2 s client timed out before its
        // first ping was answered: the agent then validated its own code
        // signature between binding the endpoint and serving it. Startup now
        // reads only its build information, before binding. The 30 s
        // deadline only covers the child process starting.
        if let Ok(Some(client)) = Client::connect_daemon(&endpoint, ANSWER_TIMEOUT) {
            break client;
        }
        assert!(Instant::now() < deadline, "control agent did not start");
        std::thread::sleep(Duration::from_millis(10));
    };
    let ping = AgentPing::from_value(client.call(Call::Ping).unwrap()).unwrap();
    assert_eq!(ping.mode, Mode::Maintenance);
    assert_eq!(ping.readiness, AgentReadiness::MaintenanceControlReady);
    assert_eq!(ping.pid, child.0.id());
    assert!(
        ModeChange::acquire(&data).is_err(),
        "serving agent must retain admission"
    );
    for call in [
        Call::Status,
        Call::Subscribe,
        Call::RequestStatus {
            request_id: Request::new(Call::Ping).id,
        },
        Call::AppShow,
        Call::InstallAcquire,
        Call::InstallConfirm { fence: 1 },
        Call::InstallRelease { fence: 1 },
        Call::RecordStart(Default::default()),
        Call::PermissionsRequest {
            permission: "microphone".into(),
        },
        Call::KickQueue,
    ] {
        match client.call(call) {
            Err(CallError::Remote(error)) => assert_eq!(error.code, "maintenance"),
            other => panic!("expected typed maintenance, got {other:?}"),
        }
        // Subscribe must not turn this connection into an event stream.
        AgentPing::from_value(client.call(Call::Ping).unwrap()).unwrap();
    }
    assert_eq!(client.call(Call::Shutdown).unwrap()["stopping"], true);
    while child.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "control shutdown did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(dir_snapshot(&library), before);
    assert_eq!(
        std::fs::read(data.join("journals/orphan/journal.jsonl")).unwrap(),
        journal
    );
    assert!(!data.join("cache").exists());
    assert!(!data.join("accounts").exists());
    assert_eq!(
        std::fs::read(data.join("config.toml")).unwrap(),
        b"invalid = [config"
    );
    assert!(!tmp.path().join("wrong-inherited-profile").exists());
    assert!(!library.join(".index").exists());
    assert!(!library.join("people").exists());
    assert!(!data.join("run/install-admission.json").exists());
    ModeChange::acquire(&data)
        .unwrap()
        .set(Mode::Normal)
        .unwrap();
}

#[test]
fn runtime_teardown_keeps_admission_until_blocking_writes_finish_on_success_and_error() {
    use broscribe_core::maintenance::{Mode, ModeChange};

    for fail in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let output = tmp.path().join("finished");
        let (parked_tx, parked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (returned_tx, returned_rx) = std::sync::mpsc::channel();
        let running_data = data.clone();
        let running_output = output.clone();
        let owner = std::thread::spawn(move || {
            let result = broscribed::server::run_admitted(&running_data, |_| async move {
                tokio::task::spawn_blocking(move || {
                    parked_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    std::fs::write(running_output, b"synthetic completed recovery").unwrap();
                });
                if fail {
                    Err(broscribe_core::Error::Internal(
                        "synthetic startup failure".into(),
                    ))
                } else {
                    Ok(())
                }
            });
            returned_tx.send(result.is_err()).unwrap();
        });
        parked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let returned_early = returned_rx.try_recv().is_ok();
        let refused = ModeChange::acquire(&data).is_err();
        let output_missing = !output.exists();
        release_tx.send(()).unwrap();
        assert_eq!(
            returned_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            fail
        );
        owner.join().unwrap();
        assert!(!returned_early, "runtime returned with a parked writer");
        assert!(refused, "teardown released admission before its writer");
        assert!(output_missing);
        assert_eq!(
            std::fs::read(output).unwrap(),
            b"synthetic completed recovery"
        );
        ModeChange::acquire(&data)
            .unwrap()
            .set(Mode::Maintenance)
            .unwrap();
    }
}

// ---- worker profile inheritance ----

#[test]
fn both_child_builders_write_only_the_explicit_profile_or_native_default() {
    use std::process::Command;

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("unrelated-cwd");
    std::fs::create_dir(&cwd).unwrap();
    for asynchronous in [false, true] {
        for overridden in [false, true] {
            let root = tmp.path().join(format!("case-{asynchronous}-{overridden}"));
            let native = root.join("native");
            let explicit = root.join("explicit");
            let library = root.join("library");
            let inherited = root.join("wrong-inherited-profile");
            // A subprocess supplies inherited A without mutating the test runner's environment.
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "profile_builder_subprocess",
                    "--ignored",
                    "--nocapture",
                ])
                .env("BROSCRIBE_DATA_DIR", &inherited)
                .env("PROFILE_NATIVE", &native)
                .env("PROFILE_EXPLICIT", &explicit)
                .env("PROFILE_LIBRARY", &library)
                .env("PROFILE_CWD", &cwd)
                .env("PROFILE_OVERRIDE", if overridden { "1" } else { "0" })
                .env("PROFILE_ASYNC", if asynchronous { "1" } else { "0" })
                .status()
                .unwrap();
            assert!(status.success());
            let (selected, untouched): (&Path, &Path) = if overridden {
                (&explicit, &native)
            } else {
                (&native, &explicit)
            };
            assert_eq!(
                std::fs::read(selected.join("child-effect")).unwrap(),
                b"synthetic profile write"
            );
            assert_eq!(
                std::fs::read(library.join("child-effect")).unwrap(),
                b"synthetic library write"
            );
            assert!(!untouched.exists());
            assert!(!inherited.exists());
        }
    }
    assert_eq!(std::fs::read_dir(cwd).unwrap().count(), 0);
}

#[test]
#[ignore = "subprocess entry point for inherited-profile regression"]
fn profile_builder_subprocess() {
    let path =
        |key| std::path::PathBuf::from(std::env::var_os(key).expect("subprocess fixture setting"));
    let (program, prefix) =
        timing_fixture::fake_worker(&["profile-effect", path("PROFILE_NATIVE").to_str().unwrap()]);
    let worker = WorkerCommand {
        program,
        prefix,
        data_dir_override: (std::env::var("PROFILE_OVERRIDE").unwrap() == "1")
            .then(|| path("PROFILE_EXPLICIT")),
    };
    let library = path("PROFILE_LIBRARY");
    let cwd = path("PROFILE_CWD");
    let status = if std::env::var("PROFILE_ASYNC").unwrap() == "1" {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                worker
                    .tokio_command(&library, &[])
                    .current_dir(&cwd)
                    .status()
                    .await
                    .unwrap()
            })
    } else {
        worker
            .std_command(&library, &[])
            .current_dir(&cwd)
            .status()
            .unwrap()
    };
    assert!(status.success());
}

#[tokio::test(flavor = "current_thread")]
async fn current_thread_runtime_smoke_covers_background_status_subscribe_and_accessory_exit() {
    let tmp = tempfile::tempdir().unwrap();
    let marker = tmp.path().join("accessory-runs");
    let accessory = synthetic_command(
        tmp.path(),
        "accessory-smoke",
        &format!("printf x >> '{}'", marker.display()),
        r#"<nul set /p "=x" >> "%~dp0accessory-runs""#,
    );
    let d = daemon_with_accessory(tmp.path(), Some(accessory));
    d.start_detection(
        Box::new(broscribe_platform::fakes::FakeMicUsageMonitor::default()),
        Box::new(broscribe_platform::fakes::FakeWindowInspector::default()),
        Box::new(broscribe_detect::FakeClock::new()),
    )
    .unwrap();
    d.start_background();

    // Status and DetectStatus run off the current-thread reactor without stalling.
    let status = d.handle(Request::new(Call::Status)).await;
    assert!(status.outcome.is_ok());
    let detect = d.handle(Request::new(Call::DetectStatus)).await;
    assert!(detect.outcome.is_ok());

    // Launch accessory twice across cooldown with no subscribers: the second
    // launch only succeeds if the async tokio::process::Command wait task
    // observed exit and cleared `accessory_running` back to false.
    d.launch_at_login(&broscribe_core::config::Config::default());
    let wait_for_len = |expected: usize| {
        let marker = marker.clone();
        async move {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if std::fs::read(&marker).is_ok_and(|b| b.len() >= expected) {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
            false
        }
    };
    assert!(wait_for_len(1).await, "first accessory launch did not run");
    tokio::time::sleep(Duration::from_millis(60)).await;
    d.launch_at_login(&broscribe_core::config::Config::default());
    assert!(
        wait_for_len(2).await,
        "second accessory launch did not run (accessory_running was not cleared on exit)"
    );

    // Subscribe + snapshot round-trip works cleanly on current_thread.
    let mut sub = d.subscribe();
    let d_snap = d.clone();
    let snapshot = tokio::task::spawn_blocking(move || d_snap.subscription_snapshot())
        .await
        .unwrap();
    assert!(matches!(snapshot.first(), Some(Event::State(_))));
    let shown = d.handle(Request::new(Call::AppShow)).await;
    assert_eq!(shown.outcome.unwrap()["subscribers"], 1);
    let ev = tokio::time::timeout(Duration::from_secs(1), sub.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ev, Event::ShowMainWindow);
    drop(sub);
    d.finish().await;
}

#[tokio::test]
async fn maintain_index_recovers_hot_vector_journal_and_defers_migration_while_recording() {
    use broscribe_core::index::{
        COMPACT_HEADROOM_BYTES, Index, QueryVector, SearchMode, SearchQuery, VectorCache,
    };
    use broscribe_core::schema::{Meeting, Segment, Source};
    use broscribe_platform::fakes::FakeSystemInfo;

    let tmp = tempfile::tempdir().unwrap();
    let d = daemon(tmp.path());
    let lib = profile_library(tmp.path());

    // 1. Seed a meeting and a genuine hot rollback journal on vectors.sqlite.
    let mut m = Meeting::new(
        broscribe_core::MeetingId::parse("m-000001").unwrap(),
        Source::Import,
        broscribe_core::schema::now(),
    );
    m.title = Some("Budget planning review".into());
    m.segments.push(Segment {
        id: 1,
        track: "system".into(),
        speaker: None,
        start: 0.0,
        end: 3.0,
        text: "Quarterly budget approved for Lisbon office.".into(),
        original_text: None,
        words: vec![],
        speech_overlap: vec![],
    });
    lib.write(|tx| {
        tx.create_meeting_dir(&m)?;
        tx.save_meeting(&m)?;
        Index::rebuild(tx)
    })
    .unwrap();
    let hash = Index::open_readonly(lib.root())
        .unwrap()
        .pending_windows("m", None)
        .unwrap()[0]
        .text_sha256
        .clone();
    let mut unit = vec![0.0f32; 1024];
    unit[0] = 1.0;
    VectorCache::seed_hot_rollback_journal_for_test(
        lib.root(),
        &[("m", &hash, unit.clone())],
        true,
    );
    assert!(!Index::open_readonly(lib.root()).unwrap().vectors_attached());

    // `maintain_index` recovers the hot journal so semantic search answers again.
    d.maintain_index();
    let idx = Index::open_readonly(lib.root()).unwrap();
    assert!(idx.vectors_attached());
    let hits = idx
        .search(&SearchQuery {
            text: Some("budget".into()),
            mode: SearchMode::Semantic,
            query_vector: Some(QueryVector {
                model: "m".into(),
                vector: unit.clone(),
            }),
            ..SearchQuery::default()
        })
        .unwrap();
    assert_eq!(hits.len(), 1);
    drop(idx);

    // 2. Seed legacy v1 f32 vectors AND delete broscribe.sqlite (stale index),
    //    then start a live recording.
    let mut v1_entries: Vec<(String, String, Vec<f32>)> = vec![("m".into(), hash, unit)];
    for i in 0..35usize {
        let mut v = vec![0.0f32; 1024];
        v[i % 1024] = 1.0;
        v1_entries.push(("z-pad".into(), format!("pad-{i:04}"), v));
    }
    let borrowed: Vec<(&str, &str, Vec<f32>)> = v1_entries
        .iter()
        .map(|(m, h, v)| (m.as_str(), h.as_str(), v.clone()))
        .collect();
    VectorCache::seed_v1_f32_for_test(lib.root(), &borrowed);
    let _ = std::fs::remove_file(Index::path(lib.root()));
    assert!(VectorCache::needs_f32_conversion(lib.root()).unwrap());

    let started = d
        .handle(Request::new(Call::RecordStart(Default::default())))
        .await;
    assert!(started.outcome.is_ok());

    // While recording: maintain_index STILL repairs the stale index, but does
    // NOT convert f32 vectors and compact_vectors does NOT compact.
    d.set_system_info(Arc::new(FakeSystemInfo::default()));
    d.maintain_index();
    assert_eq!(d.state().index, IndexState::Current);
    assert!(Index::path(lib.root()).is_file());
    assert!(
        VectorCache::needs_f32_conversion(lib.root()).unwrap(),
        "vector conversion must not run while recording"
    );
    d.compact_vectors();
    assert!(VectorCache::needs_f32_conversion(lib.root()).unwrap());

    // Stop recording: now maintain_index converts f32->f16, sets compact flag,
    // and does NOT run compaction even with low disk space.
    let stopped = d.handle(stop_active(&d)).await;
    assert!(stopped.outcome.is_ok());
    let size_before_compact = std::fs::metadata(VectorCache::path(lib.root()))
        .unwrap()
        .len();
    d.set_system_info(Arc::new(FakeSystemInfo {
        free_disk_bytes: COMPACT_HEADROOM_BYTES / 2,
        ..FakeSystemInfo::default()
    }));
    d.maintain_index();
    assert!(!VectorCache::needs_f32_conversion(lib.root()).unwrap());
    assert!(
        VectorCache::needs_compaction(lib.root()).unwrap(),
        "maintain_index must leave compaction to the hourly pass"
    );

    // 3. Hourly compaction defers on low FakeSystemInfo free space, defers while
    //    recording even with ample free space, and compacts once idle with headroom.
    d.compact_vectors();
    assert!(
        VectorCache::needs_compaction(lib.root()).unwrap(),
        "compaction must defer when free_disk_bytes < file + 1 GiB"
    );
    d.set_system_info(Arc::new(FakeSystemInfo {
        free_disk_bytes: size_before_compact + COMPACT_HEADROOM_BYTES + 1024,
        ..FakeSystemInfo::default()
    }));
    let started_again = d
        .handle(Request::new(Call::RecordStart(Default::default())))
        .await;
    assert!(started_again.outcome.is_ok());
    d.compact_vectors();
    assert!(
        VectorCache::needs_compaction(lib.root()).unwrap(),
        "compaction must defer while recording even with ample free space"
    );
    let stopped_again = d.handle(stop_active(&d)).await;
    assert!(stopped_again.outcome.is_ok());
    d.compact_vectors();
    assert!(!VectorCache::needs_compaction(lib.root()).unwrap());
    let size_after_compact = std::fs::metadata(VectorCache::path(lib.root()))
        .unwrap()
        .len();
    assert!(
        size_after_compact < size_before_compact,
        "expected shrink: before={size_before_compact} after={size_after_compact}"
    );
}

#[tokio::test]
async fn retention_loop_compacts_on_compact_every_without_spinning_on_poll_every() {
    use broscribe_core::index::{COMPACT_HEADROOM_BYTES, VectorCache};
    use broscribe_platform::SystemInfo;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    struct CountingSystemInfo {
        free: AtomicU64,
        calls: AtomicUsize,
    }
    impl SystemInfo for CountingSystemInfo {
        fn chip(&self) -> String {
            "Fake Chip".into()
        }
        fn memory_bytes(&self) -> u64 {
            16 << 30
        }
        fn free_disk_bytes(&self, _path: &Path) -> Result<u64> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.free.load(Ordering::SeqCst))
        }
        fn cpu_cores(&self) -> usize {
            4
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let worker = synthetic_command(tmp.path(), "worker", "exit 0", "exit /b 0");
    let mut cfg = DaemonConfig::new(
        tmp.path().join("library"),
        tmp.path().join("data"),
        tmp.path().join("cache"),
        worker,
    );
    cfg.data_dir_overridden = true;
    cfg.poll_every = Duration::from_millis(20);
    cfg.compact_every = Duration::from_secs(1);
    cfg.retention_every = Duration::from_secs(60);
    let admission = Arc::new(
        broscribe_core::maintenance::ModeLease::acquire(
            &cfg.data_dir,
            broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
        )
        .unwrap(),
    );
    let d = Daemon::new(cfg, Arc::new(Engine), Arc::new(Probe), admission).unwrap();
    d.set_setup_devices(
        Arc::new(broscribe_platform::devices::FakeDeviceInfo::default()),
        Arc::new(broscribe_platform::fakes::FakeMicCapture::new(16000)),
    );
    d.set_reader_monitor(Arc::new(
        broscribe_platform::fakes::FakeMicUsageMonitor::default(),
    ));
    d.finish_startup();

    let lib = profile_library(tmp.path());
    let owned: Vec<(String, Vec<f32>)> = (0..40usize)
        .map(|i| {
            let mut v = vec![0.0f32; 1024];
            v[i % 1024] = 1.0;
            (format!("h-{i:04}"), v)
        })
        .collect();
    let borrowed: Vec<(&str, &str, Vec<f32>)> = owned
        .iter()
        .map(|(h, v)| ("m", h.as_str(), v.clone()))
        .collect();
    VectorCache::seed_v1_f32_for_test(lib.root(), &borrowed);
    VectorCache::convert_f32_in_turns(&lib, None, &mut None, || false).unwrap();
    assert!(VectorCache::needs_compaction(lib.root()).unwrap());
    let size_before = std::fs::metadata(VectorCache::path(lib.root()))
        .unwrap()
        .len();

    // Start with low free space so the initial startup pass defers compaction.
    let info = Arc::new(CountingSystemInfo {
        free: AtomicU64::new(COMPACT_HEADROOM_BYTES / 2),
        calls: AtomicUsize::new(0),
    });
    d.set_system_info(Arc::clone(&info) as Arc<dyn SystemInfo>);
    d.start_background();

    // Wait for the startup pass's compaction check.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while info.calls.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "startup pass did not check compaction"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let calls_after_startup = info.calls.load(Ordering::SeqCst);
    assert!(VectorCache::needs_compaction(lib.root()).unwrap());

    // Across multiple 20 ms poll_every ticks (< 1 s compact_every), deferred
    // compaction must NOT spin or retry on poll_every.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        info.calls.load(Ordering::SeqCst),
        calls_after_startup,
        "poll_every ticks must not retry deferred compaction"
    );

    // Raise free space: compaction must run on the 1 s compact_every cadence
    // without waiting 60 s for retention_every.
    info.free.store(u64::MAX, Ordering::SeqCst);
    let compact_deadline = std::time::Instant::now() + Duration::from_secs(3);
    while VectorCache::needs_compaction(lib.root()).unwrap() {
        assert!(
            std::time::Instant::now() < compact_deadline,
            "compaction did not fire on compact_every cadence"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let size_after = std::fs::metadata(VectorCache::path(lib.root()))
        .unwrap()
        .len();
    assert!(
        size_after < size_before,
        "expected shrink: before={size_before} after={size_after}"
    );
    d.finish().await;
}
