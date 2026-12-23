//! Full-stack state-machine property tests covering real `broscribed::Daemon`
//! startup recovery and real `broscribe uninstall --remove-data` (in isolated
//! copies) alongside deletion, retention, import, discard, playback preparation
//! and startup sweeps (properties 1–6).
//!
//! Default CI mode runs 12–16 cases per property (or `PROPTEST_CASES`).
//! Set `BROSCRIBE_PROPTEST_LONG=1` to run the full case counts.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use broscribe_capture::journal::{self, JournalWriter, SessionMeta, SessionState, Track};
use broscribe_cli::{Deps, run_isolated as cli_run};
use broscribe_core::cleanup::LeftItem;
use broscribe_core::config::{Config, Retention};
use broscribe_core::ledger::{self, Kind as LedgerKind, Owner, Store};
use broscribe_core::lifecycle::{
    self, CaptureOwnership, DeleteOptions, DeleteState, SESSION_MANIFEST,
};
use broscribe_core::maintenance::ModeLease;
use broscribe_core::ops;
use broscribe_core::queue::{JobId, JobState, Queue, RECORD_FINAL_KIND};
use broscribe_core::schema::{
    self, Handling, Meeting, Processing, ProcessingStatus, Recording, RecordingState, Source,
};
use broscribe_core::{Library, MeetingId};
use broscribe_ipc::{
    CaptureEngine, CaptureOutputs, OrphanFailure, OrphanRecovery, RecordJobInput, SessionConfig,
    SessionHandle, StoppedSession,
};
use broscribe_models::fakes::FakeModelProvider;
use broscribe_models::{ExecutionContext, ModelProvider};
use broscribe_pipeline::Env;
use broscribe_pipeline::import::{ImportOptions, import_file};
use broscribe_pipeline::retention::{self, Locations, RecordingOutcome, RetentionOptions};
use broscribe_pipeline::worker::{WorkerOptions, work_queue};
use broscribe_platform::encoder::{FakeEncodedDecoder, FakeEncoder};
use broscribe_platform::fakes::{
    FakeAgentInstanceProbe, FakeAutostart, FakeBrowserLauncher, FakeMicCapture, FakePaths,
    FakeProcessProbe, FakeProcessTreeControl, FakeSecretStore, FakeTrustStore,
};
use broscribe_platform::symphonia_decoder::SymphoniaDecoder;
use broscribe_platform::uninstall::FakeDesktopUninstall;
use broscribe_platform::{DecoderChain, UnsupportedCalendarAuthority};
use broscribed::{Daemon, DaemonConfig, WorkerCommand};
use chrono::{DateTime, FixedOffset, TimeDelta};
use proptest::prelude::*;
use serde_json::Value;

fn proptest_config(default_cases: u32, long_cases: u32) -> ProptestConfig {
    let cases = if let Ok(raw) = std::env::var("PROPTEST_CASES")
        && let Ok(parsed) = raw.parse::<u32>()
    {
        parsed
    } else if std::env::var("BROSCRIBE_PROPTEST_LONG")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        long_cases
    } else {
        default_cases
    };
    ProptestConfig {
        cases,
        max_shrink_iters: 256,
        failure_persistence: Some(Box::new(
            proptest::test_runner::FileFailurePersistence::Direct(
                "tests/proptest-regressions/engine_state_machine.txt",
            ),
        )),
        ..ProptestConfig::default()
    }
}

/// Real orphan-recovery adapter matching `broscribe-capture/src/session.rs` without touching OS audio.
struct RecoveryCaptureEngine;

impl CaptureEngine for RecoveryCaptureEngine {
    fn start(
        &self,
        _: SessionConfig,
        _: CaptureOutputs,
    ) -> broscribe_core::Result<Box<dyn SessionHandle>> {
        Err(broscribe_core::Error::Unsupported(
            "synthetic recovery engine".into(),
        ))
    }

    fn recover_orphans(
        &self,
        root: &Path,
        library_root: &Path,
    ) -> broscribe_core::Result<OrphanRecovery> {
        let recovery = journal::recover_orphans(root, library_root)?;
        let failed = recovery
            .failed
            .iter()
            .map(|failure| {
                let session_id = failure
                    .dir
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                OrphanFailure {
                    session_id,
                    journal_dir: failure.dir.clone(),
                    code: failure.error.code().to_owned(),
                    corrupt: failure.corrupt(),
                }
            })
            .collect();
        let recovered = recovery
            .recovered
            .into_iter()
            .map(|session| StoppedSession {
                session_id: session.manifest.session_id,
                journal_dir: session.dir,
            })
            .collect();
        Ok(OrphanRecovery { recovered, failed })
    }
}

fn write_wav(path: &Path, rate: u32, samples: &[f32]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let data_len = u32::try_from(samples.len() * 2).unwrap();
    let mut b = Vec::with_capacity(44 + data_len as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&rate.to_le_bytes());
    b.extend_from_slice(&(rate * 2).to_le_bytes());
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&16u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for &x in samples {
        let v = (x.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16;
        b.extend_from_slice(&v.to_le_bytes());
    }
    fs::write(path, b).unwrap();
}

fn write_fast_wav(path: &Path, seed: usize) {
    let freqs = [220.0f32, 330.0, 440.0, 660.0];
    let f = freqs[seed % freqs.len()];
    let samples: Vec<f32> = (0..4_800)
        .map(|i| 0.35 * (2.0 * std::f32::consts::PI * f * (i as f32) / 16_000.0).sin())
        .collect();
    write_wav(path, 16_000, &samples);
}

fn sha256_file(path: &Path) -> Option<(String, u64)> {
    let bytes = fs::read(path).ok()?;
    let len = bytes.len() as u64;
    Some((schema::sha256_hex(&bytes), len))
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    if !src.exists() {
        return;
    }
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let ty = entry.file_type().unwrap();
        if ty.is_dir() {
            copy_dir_recursive(&src_path, &dst_path);
        } else if ty.is_file() {
            // Skip lock files that shouldn't be copied across profiles.
            if entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.ends_with(".lock") || n == "broscribed.pid")
            {
                continue;
            }
            // Uninstall only deletes a chunk with the file identity its manifest
            // names, so a plain copy of one could never be deleted by mistake.
            if src_path.extension().is_some_and(|ext| ext == "f32") {
                fs::hard_link(&src_path, &dst_path).unwrap();
            } else {
                fs::copy(&src_path, &dst_path).unwrap();
            }
        }
    }
}

fn run_cli_json(deps: &Deps, args: &[&str]) -> (i32, Value) {
    let argv: Vec<OsString> = ["broscribe", "--json"]
        .into_iter()
        .chain(args.iter().copied())
        .map(OsString::from)
        .collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = cli_run(argv, deps, &mut out, &mut err);
    let value = serde_json::from_slice(&out).unwrap_or_else(|e| {
        panic!(
            "CLI did not emit valid JSON (exit={code}): {e}\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out),
            String::from_utf8_lossy(&err),
        )
    });
    (code, value)
}

/// Checks that `uninstall` answered with a report of its steps, not an error,
/// and that its exit status agrees. Returns whether it refused to remove anything.
fn uninstall_refused(code: i32, report: &Value, dry_run: bool) -> bool {
    assert_eq!(
        report["uninstall_report"], true,
        "uninstall gave no report (exit={code}): {report}"
    );
    assert_eq!(report["dry_run"], dry_run, "{report}");
    let steps = report["steps"].as_array().unwrap();
    assert!(!steps.is_empty(), "{report}");
    let refused = steps.iter().any(|step| step["status"] == "failed");
    assert_eq!(report["ready"], !refused, "{report}");
    let expected = match (refused, dry_run) {
        (false, _) => 0,
        (true, true) => 2,
        (true, false) => 1,
    };
    assert_eq!(code, expected, "{report}");
    refused
}

/// The profile of a harness copied into its own home, so uninstall never
/// changes the running one.
struct ProfileCopy {
    _home: tempfile::TempDir,
    deps: Deps,
    /// Each live root with its copy.
    roots: [(PathBuf, PathBuf); 3],
    data: PathBuf,
}

impl ProfileCopy {
    fn new(h: &FullHarness) -> Self {
        let home = tempfile::tempdir().unwrap();
        let deps = isolated_cli_deps(&fs::canonicalize(home.path()).unwrap());
        let data = deps.paths.data_dir();
        let library = deps.paths.default_library_dir();
        let roots = [
            (h.data_dir.clone(), data.clone()),
            (h.cache_dir.clone(), deps.paths.cache_dir()),
            (h.lib_root.clone(), library.clone()),
        ];
        for (live, copy) in &roots {
            copy_dir_recursive(live, copy);
        }
        // Point the copied config.toml at the copied library (NOT the live library!).
        let mut config = Config::load(&data).unwrap();
        config.library = Some(library.clone());
        config.save(&data).unwrap();
        assert_eq!(Config::load(&data).unwrap().library, Some(library));
        // Re-claim profile identity on the copy so uninstall recognizes it as a valid profile.
        drop(ModeLease::acquire(&data, Duration::ZERO).unwrap());
        Self {
            _home: home,
            deps,
            roots,
            data,
        }
    }

    /// Where the copy of a live profile file is; `None` for files outside the profile.
    fn path_of(&self, live: &Path) -> Option<PathBuf> {
        self.roots
            .iter()
            .find_map(|(root, copy)| Some(copy.join(live.strip_prefix(root).ok()?)))
    }

    /// Runs `uninstall --remove-data` and returns whether it refused, with its report.
    fn uninstall(&self, discard_unsaved: bool, dry_run: bool) -> (bool, Value) {
        let mut args = vec!["uninstall", "--remove-data"];
        args.push(if dry_run { "--dry-run" } else { "--yes" });
        if discard_unsaved {
            args.push("--discard-unsaved");
        }
        let (code, report) = run_cli_json(&self.deps, &args);
        (uninstall_refused(code, &report, dry_run), report)
    }
}

fn isolated_cli_deps(home_root: &Path) -> Deps {
    let install = home_root.join("install");
    fs::create_dir_all(&install).unwrap();
    let mut agents = broscribe_cli::AgentEnv::isolated(home_root);
    agents.uninstall = Arc::new(FakeDesktopUninstall {
        installation: Some(broscribe_platform::stable_path(&install)),
        ..Default::default()
    });
    Deps {
        clock: broscribe_cli::system_clock(),
        paths: Box::new(FakePaths::new(home_root)),
        updates: broscribe_cli::UpdateDeps::with_transport(
            Arc::new(broscribe_platform::update::FakeUpdatePlatform::new(
                install,
                "synthetic-test-target",
            )),
            Arc::new(broscribe_updates::FakeTransport::default()),
        ),
        models: Box::new(FakeModelProvider::default()),
        decoder: DecoderChain::new(vec![
            Box::new(FakeEncodedDecoder),
            Box::new(SymphoniaDecoder::new()),
        ]),
        process: Box::new(FakeProcessProbe::new(std::process::id())),
        mic: Box::new(FakeMicCapture::new(16_000)),
        secrets: Arc::new(FakeSecretStore::default()),
        browser: Arc::new(FakeBrowserLauncher::default()),
        agent_instance: Box::new(FakeAgentInstanceProbe::default()),
        autostart: Box::new(FakeAutostart::default()),
        agents,
        execution: ExecutionContext::new(
            Arc::new(FakeProcessTreeControl::default()),
            Arc::new(FakeTrustStore::default()),
        ),
        daemon_stop_wait: None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileOrigin {
    ThisVersion,
    PreUpgrade,
    Outside,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileRole {
    Recording,
    PlaybackCache,
    LegacyPlaybackCache,
    JournalFile,
    MeetingRecord,
    OutsideFile,
    ImportSource,
}

#[derive(Clone, Debug)]
struct TrackedFile {
    path: PathBuf,
    origin: FileOrigin,
    role: FileRole,
    sha256: String,
    len: u64,
    mutated_outside: bool,
    consumed_by_move: bool,
    removed_by_harness: bool,
}

impl TrackedFile {
    fn is_strictly_protected(&self) -> bool {
        if self.removed_by_harness || self.consumed_by_move {
            return false;
        }
        match self.origin {
            FileOrigin::Outside => true,
            FileOrigin::PreUpgrade => !matches!(self.role, FileRole::MeetingRecord),
            FileOrigin::ThisVersion => self.mutated_outside,
        }
    }
}

#[derive(Clone, Debug)]
struct SessionInfo {
    session_id: String,
    journal_dir: PathBuf,
    saved_meeting: Option<MeetingId>,
    discarded: bool,
    corrupt_manifest: bool,
}

#[derive(Clone, Debug)]
struct MeetingInfo {
    id: MeetingId,
    dir: PathBuf,
    deleted: bool,
    recording_deleted: bool,
}

#[derive(Clone, Debug)]
enum FullAction {
    RecordAndSave,
    RecordCrashedUnfinished,
    RecordStoppedUnqueued,
    ImportCopyOrMove { is_move: bool },
    CreatePreUpgrade { with_legacy_cache: bool },
    PlaceOutsideFile { slot: usize, location: OutsideSpot },
    ReplaceFileSameName { slot: usize, target_audio: bool },
    DeleteMeeting { slot: usize },
    DeleteRecording { slot: usize },
    DiscardSession { slot: usize },
    PrepareAudio { slot: usize },
    RunStorageRule { delete_immediately: bool },
    StartupSweep { advance_hours: i64 },
    RestartAgentRecovery,
    UninstallRemoveDataInCopy { discard_unsaved: bool },
}

#[derive(Clone, Copy, Debug)]
enum OutsideSpot {
    MeetingDir,
    JournalDir,
    CacheDir,
    LibraryRoot,
    DataDir,
}

fn arb_full_action() -> impl Strategy<Value = FullAction> {
    prop_oneof![
        3 => Just(FullAction::RecordAndSave),
        3 => Just(FullAction::RecordCrashedUnfinished),
        2 => Just(FullAction::RecordStoppedUnqueued),
        2 => any::<bool>().prop_map(|is_move| FullAction::ImportCopyOrMove { is_move }),
        2 => any::<bool>().prop_map(|with_legacy_cache| FullAction::CreatePreUpgrade {
            with_legacy_cache,
        }),
        4 => (
            0usize..8,
            prop_oneof![
                Just(OutsideSpot::MeetingDir),
                Just(OutsideSpot::JournalDir),
                Just(OutsideSpot::CacheDir),
                Just(OutsideSpot::LibraryRoot),
                Just(OutsideSpot::DataDir),
            ],
        ).prop_map(|(slot, location)| FullAction::PlaceOutsideFile { slot, location }),
        3 => (0usize..8, any::<bool>())
            .prop_map(|(slot, target_audio)| FullAction::ReplaceFileSameName { slot, target_audio }),
        3 => (0usize..8).prop_map(|slot| FullAction::DeleteMeeting { slot }),
        3 => (0usize..8).prop_map(|slot| FullAction::DeleteRecording { slot }),
        3 => (0usize..8).prop_map(|slot| FullAction::DiscardSession { slot }),
        2 => (0usize..8).prop_map(|slot| FullAction::PrepareAudio { slot }),
        3 => any::<bool>()
            .prop_map(|delete_immediately| FullAction::RunStorageRule { delete_immediately }),
        2 => prop_oneof![Just(2i64), Just(25i64)]
            .prop_map(|advance_hours| FullAction::StartupSweep { advance_hours }),
        5 => Just(FullAction::RestartAgentRecovery),
        3 => any::<bool>()
            .prop_map(|discard_unsaved| FullAction::UninstallRemoveDataInCopy { discard_unsaved }),
    ]
}

struct FullHarness {
    _tmp: tempfile::TempDir,
    data_dir: PathBuf,
    cache_dir: PathBuf,
    journal_root: PathBuf,
    lib_root: PathBuf,
    inbox: PathBuf,
    lib: Library,
    config: Config,
    chain: DecoderChain,
    probe: FakeProcessProbe,
    execution: ExecutionContext,
    encoder: Arc<FakeEncoder>,
    secrets: Arc<FakeSecretStore>,
    admission: Arc<ModeLease>,
    now: DateTime<FixedOffset>,
    seq: usize,
    files: BTreeMap<PathBuf, TrackedFile>,
    meetings: Vec<MeetingInfo>,
    sessions: Vec<SessionInfo>,
}

impl FullHarness {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let data_dir = root.join("data");
        let cache_dir = root.join("cache");
        let lib_root = root.join("library");
        let inbox = root.join("inbox");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::create_dir_all(&inbox).unwrap();

        let admission = Arc::new(ModeLease::acquire(&data_dir, Duration::ZERO).unwrap());
        let mut config = Config::default();
        config.library = Some(lib_root.clone());
        config.save(&data_dir).unwrap();

        let lib = Library::open(&lib_root)
            .unwrap()
            .with_mode_lease(Arc::clone(&admission))
            .unwrap();
        let journal_root = lifecycle::journal_root(&data_dir);
        fs::create_dir_all(&journal_root).unwrap();
        lib.write(|tx| ledger::migrate_library(tx)).unwrap();

        let chain = DecoderChain::new(vec![
            Box::new(FakeEncodedDecoder),
            Box::new(SymphoniaDecoder::new()),
        ]);

        Self {
            _tmp: tmp,
            data_dir,
            cache_dir,
            journal_root,
            lib_root,
            inbox,
            lib,
            config,
            chain,
            probe: FakeProcessProbe::new(std::process::id()),
            execution: ExecutionContext::new(
                Arc::new(FakeProcessTreeControl::default()),
                Arc::new(FakeTrustStore::default()),
            ),
            encoder: Arc::new(FakeEncoder::default()),
            secrets: Arc::new(FakeSecretStore::default()),
            admission,
            now: schema::now(),
            seq: 0,
            files: BTreeMap::new(),
            meetings: Vec::new(),
            sessions: Vec::new(),
        }
    }

    fn next_id(&mut self) -> usize {
        self.seq += 1;
        self.seq
    }

    fn env(&self) -> Env<'_> {
        Env {
            lib: &self.lib,
            config: &self.config,
            decoders: &self.chain,
            probe: &self.probe,
            execution: &self.execution,
            progress: None,
        }
    }

    fn track(&mut self, path: PathBuf, origin: FileOrigin, role: FileRole) {
        if let Some((sha256, len)) = sha256_file(&path) {
            self.files.insert(
                path.clone(),
                TrackedFile {
                    path,
                    origin,
                    role,
                    sha256,
                    len,
                    mutated_outside: false,
                    consumed_by_move: false,
                    removed_by_harness: false,
                },
            );
        }
    }

    fn track_dir_recursive(&mut self, dir: &Path, origin: FileOrigin, role: FileRole) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                self.track_dir_recursive(&p, origin, role);
            } else if p.is_file() {
                self.track(p, origin, role);
            }
        }
    }

    fn assert_property_1(&self, ctx: &str) {
        for tf in self.files.values() {
            if !tf.is_strictly_protected() {
                continue;
            }
            let actual = sha256_file(&tf.path);
            assert_eq!(
                actual.as_ref().map(|(s, l)| (s.as_str(), *l)),
                Some((tf.sha256.as_str(), tf.len)),
                "Property 1 violated after {ctx}: protected file {:?} (origin={:?}, role={:?}, mutated={}) changed or vanished (expected sha={} len={}, got {:?})",
                tf.path,
                tf.origin,
                tf.role,
                tf.mutated_outside,
                tf.sha256,
                tf.len,
                actual,
            );
        }
    }

    fn assert_left_in_place(&self, items: &[LeftItem], ctx: &str) {
        let details = LeftItem::details(items);
        for item in items {
            assert!(
                fs::symlink_metadata(&item.path).is_ok(),
                "Property 2 violated after {ctx}: left_in_place item {:?} missing on disk",
                item.path
            );
            assert!(
                details.contains(&item.path.display().to_string()),
                "Property 2 violated after {ctx}: left_in_place item {:?} missing from Copy details",
                item.path
            );
        }
    }

    fn create_journal(&mut self, finish: bool) -> (String, PathBuf) {
        let n = self.next_id();
        let session_id = format!("full-sess-{n}");
        let meta = SessionMeta {
            library_root: Some(self.lib.root().to_path_buf()),
            title: Some(format!("Full Session {n}")),
            ..SessionMeta::default()
        };
        let mut writer = JournalWriter::create(
            &self.journal_root,
            &session_id,
            meta,
            5.0,
            88_000 + n as u32,
        )
        .unwrap();
        writer
            .set_started_at((self.now - TimeDelta::minutes(5)).to_utc())
            .unwrap();
        let audio: Vec<f32> = (0..16_000)
            .map(|i| 0.35 * (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 16_000.0).sin())
            .collect();
        for track in Track::ALL {
            writer.begin_segment(track, 0, None, 16_000, 0).unwrap();
            writer.append(track, 0, &audio).unwrap();
        }
        let dir = writer.dir().to_path_buf();
        if finish {
            writer.finish(1_000_000_000, "user").unwrap();
        } else {
            drop(writer);
        }
        Store::journal(&self.journal_root, self.lib.root())
            .record(
                &Owner::Session(session_id.clone()),
                &dir,
                LedgerKind::Journal,
            )
            .unwrap();
        self.track_dir_recursive(&dir, FileOrigin::ThisVersion, FileRole::JournalFile);
        (session_id, dir)
    }

    fn reconcile_worker_summary(&mut self, summary: &broscribe_pipeline::worker::WorkerSummary) {
        for meeting_id in &summary.imported {
            if let Ok(dir) = self.lib.meeting_dir(meeting_id)
                && let Ok(m) = self.lib.load_meeting(meeting_id)
            {
                let rec = lifecycle::owned_recording_file(&dir, &m);
                self.track(
                    dir.join(broscribe_core::paths::MEETING_JSON),
                    FileOrigin::ThisVersion,
                    FileRole::MeetingRecord,
                );
                if let Some(rec_path) = &rec {
                    self.track(
                        rec_path.clone(),
                        FileOrigin::ThisVersion,
                        FileRole::Recording,
                    );
                }
                if let Some(sid) = lifecycle::recording_session(&m)
                    && let Some(s) = self.sessions.iter_mut().find(|s| s.session_id == sid)
                {
                    s.saved_meeting = Some(meeting_id.clone());
                }
                if !self.meetings.iter().any(|mm| mm.id == *meeting_id) {
                    self.meetings.push(MeetingInfo {
                        id: meeting_id.clone(),
                        dir,
                        deleted: false,
                        recording_deleted: false,
                    });
                }
            }
        }
    }

    fn act_record_and_save(&mut self) {
        if self.meetings.iter().filter(|m| !m.deleted).count() >= 4 {
            return;
        }
        let (session_id, journal_dir) = self.create_journal(true);
        self.sessions.push(SessionInfo {
            session_id: session_id.clone(),
            journal_dir: journal_dir.clone(),
            saved_meeting: None,
            discarded: false,
            corrupt_manifest: false,
        });
        let input = RecordJobInput {
            session_id: session_id.clone(),
            journal_dir,
            cutoff: None,
        };
        let queue = Queue::open(self.lib.root()).unwrap();
        let _ = self
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    &session_id,
                    serde_json::to_value(&input).unwrap(),
                )
            })
            .unwrap();
        let opts = WorkerOptions::new(
            self.cache_dir.clone(),
            self.encoder.clone(),
            self.data_dir.clone(),
            self.secrets.clone(),
            Arc::new(UnsupportedCalendarAuthority),
        );
        let provider = FakeModelProvider::default();
        let mut events = Vec::new();
        let mut collect = |ev: &broscribe_pipeline::worker::WorkerEvent| events.push(ev.clone());
        let summary = work_queue(&self.env(), &provider, &opts, &mut collect).unwrap();
        self.reconcile_worker_summary(&summary);
        let saved = self
            .sessions
            .iter()
            .find(|s| s.session_id == session_id)
            .and_then(|s| s.saved_meeting.as_ref());
        assert!(
            saved.is_some(),
            "RecordAndSave worker did not publish {session_id}: summary={summary:?} events={events:?}"
        );
    }

    fn act_restart_agent_recovery(&mut self, ctx: &str) {
        // Real `broscribed::Daemon` startup recovery pass!
        let cfg = DaemonConfig::new(
            self.lib_root.clone(),
            self.data_dir.clone(),
            self.cache_dir.clone(),
            WorkerCommand::new("/bin/false"),
        );
        let daemon = Daemon::new(
            cfg,
            Arc::new(RecoveryCaptureEngine),
            Arc::new(FakeProcessProbe::new(std::process::id())),
            Arc::clone(&self.admission),
        )
        .unwrap();
        daemon.finish_startup();
        let state = daemon.state();
        let stopped_ids: BTreeSet<String> =
            state.stopped.iter().map(|s| s.session_id.clone()).collect();
        let queue = Queue::open(self.lib.root()).unwrap();

        for s in &self.sessions {
            if s.saved_meeting.is_some() {
                // Property 6a: startup recovery MUST NEVER turn a saved recording back into unsaved!
                assert!(
                    !stopped_ids.contains(&s.session_id),
                    "Property 6 violated after {ctx}: Daemon startup recovery turned saved session {} back into unsaved (state.stopped={:?})",
                    s.session_id,
                    state.stopped,
                );
                // Property 6b: no fresh Queued final job created for an already-saved recording.
                let job_id = JobId::for_key(RECORD_FINAL_KIND, &s.session_id);
                if let Ok(job) = queue.get(&job_id) {
                    assert_ne!(
                        job.state,
                        JobState::Queued,
                        "Property 6 violated after {ctx}: saved session {} was re-queued after Daemon restart",
                        s.session_id,
                    );
                }
            } else if !s.discarded && !s.corrupt_manifest {
                // Property 6c: unsaved recording must NOT be lost!
                assert!(
                    s.journal_dir.exists(),
                    "Property 6 violated after {ctx}: unsaved journal {:?} vanished on Daemon startup recovery",
                    s.journal_dir,
                );
                let manifest = journal::load_manifest(&s.journal_dir).unwrap();
                assert_eq!(
                    manifest.state,
                    SessionState::Stopped,
                    "Property 6 violated after {ctx}: crashed journal {} not transitioned to Stopped",
                    s.session_id,
                );
                assert!(
                    stopped_ids.contains(&s.session_id),
                    "Property 6 violated after {ctx}: unsaved recording {} missing from Daemon state.stopped ({:?})",
                    s.session_id,
                    state.stopped,
                );
            }
        }
    }

    /// Puts outside bytes in a tracked file, or in a new file under the same name.
    fn replace_file(&mut self, path: &Path, in_place: bool) {
        let bytes = format!("replaced-by-outside-{}\n", self.next_id()).into_bytes();
        if !in_place {
            fs::remove_file(path).unwrap();
        }
        fs::write(path, &bytes).unwrap();
        let tf = self.files.get_mut(path).unwrap();
        tf.sha256 = schema::sha256_hex(&bytes);
        tf.len = bytes.len() as u64;
        tf.mutated_outside = true;
    }

    /// Whether a journal still holds audio, which `uninstall --remove-data`
    /// only deletes with `--discard-unsaved`.
    fn journals_hold_audio(&self) -> bool {
        self.sessions.iter().any(|s| {
            Track::ALL.iter().any(|track| {
                fs::read_dir(s.journal_dir.join(track.as_str()))
                    .into_iter()
                    .flatten()
                    .flatten()
                    .any(|entry| entry.path().extension().is_some_and(|ext| ext == "f32"))
            })
        })
    }

    fn act_uninstall_remove_data_in_copy(&self, discard_unsaved: bool, ctx: &str) -> ProfileCopy {
        let copy = ProfileCopy::new(self);
        // Outside files in the library, cache and data folders, pre-upgrade recordings and
        // replaced files MUST survive `uninstall --remove-data`. BroScribe's own playback cache
        // folder is cleared on purpose (`profile_cleanup.json` lists `playback/~.wav`).
        let protected: Vec<(PathBuf, &TrackedFile)> = self
            .files
            .values()
            .filter(|tf| tf.is_strictly_protected() && tf.role != FileRole::LegacyPlaybackCache)
            .filter_map(|tf| Some((copy.path_of(&tf.path)?, tf)))
            .collect();
        let assert_protected = |when: &str| {
            for (path, tf) in &protected {
                assert_eq!(
                    sha256_file(path),
                    Some((tf.sha256.clone(), tf.len)),
                    "Property 1 violated after {ctx}: {when} (discard_unsaved={discard_unsaved}) altered protected file {path:?} (origin={:?}, role={:?})",
                    tf.origin,
                    tf.role,
                );
            }
        };
        assert_protected("copying the profile");

        // 1. Dry-run must change NOTHING.
        let expect_refusal = !discard_unsaved && self.journals_hold_audio();
        let (refused, plan) = copy.uninstall(discard_unsaved, true);
        assert_eq!(refused, expect_refusal, "after {ctx}: {plan}");
        assert_protected("uninstall --remove-data --dry-run");
        let config = copy.data.join("config.toml");
        assert!(config.is_file(), "--dry-run removed {config:?} after {ctx}");

        // 2. Real uninstall --remove-data --yes on the isolated copy.
        let (refused, report) = copy.uninstall(discard_unsaved, false);
        assert_eq!(refused, expect_refusal, "after {ctx}: {report}");
        for step in report["steps"].as_array().unwrap() {
            assert!(
                step["status"] != "failed"
                    || step["detail"].as_str().unwrap().contains("recording"),
                "refused for another reason than unsaved audio after {ctx}: {report}"
            );
        }
        assert_protected("uninstall --remove-data");
        // BroScribe's own config goes exactly when the uninstall really ran.
        assert_eq!(config.exists(), refused, "after {ctx}: {report}");
        for (path, tf) in &protected {
            assert!(
                refused
                    || tf.role != FileRole::JournalFile
                    || report["steps"].as_array().unwrap().iter().any(|step| {
                        step["status"] == "kept"
                            && step["path"].as_str().map(Path::new) == Some(path)
                    }),
                "kept journal file {path:?} is missing from the report after {ctx}: {report}"
            );
        }

        // Property 2: every step reported as "kept" in the uninstall JSON report must actually
        // exist on disk!
        for step in report["steps"].as_array().unwrap() {
            if step["status"] == "kept"
                && let Some(path_str) = step["path"].as_str()
            {
                assert!(
                    fs::symlink_metadata(path_str).is_ok(),
                    "Property 2 violated after {ctx}: uninstall reported kept path {path_str:?} that does not exist on disk"
                );
            }
        }
        copy
    }

    fn execute(&mut self, action: &FullAction, step: usize) {
        let ctx = format!("step {step} ({action:?})");
        match action {
            FullAction::RecordAndSave => self.act_record_and_save(),
            FullAction::RecordCrashedUnfinished => {
                if self
                    .sessions
                    .iter()
                    .filter(|s| !s.discarded && s.saved_meeting.is_none())
                    .count()
                    < 3
                {
                    let (session_id, journal_dir) = self.create_journal(false);
                    self.sessions.push(SessionInfo {
                        session_id,
                        journal_dir,
                        saved_meeting: None,
                        discarded: false,
                        corrupt_manifest: false,
                    });
                }
            }
            FullAction::RecordStoppedUnqueued => {
                if self
                    .sessions
                    .iter()
                    .filter(|s| !s.discarded && s.saved_meeting.is_none())
                    .count()
                    < 3
                {
                    let (session_id, journal_dir) = self.create_journal(true);
                    self.sessions.push(SessionInfo {
                        session_id,
                        journal_dir,
                        saved_meeting: None,
                        discarded: false,
                        corrupt_manifest: false,
                    });
                }
            }
            FullAction::ImportCopyOrMove { is_move } => {
                if self.meetings.iter().filter(|m| !m.deleted).count() >= 4 {
                    return;
                }
                let n = self.next_id();
                let src = self.inbox.join(format!("cli-import-{n}.wav"));
                write_fast_wav(&src, n);
                self.track(src.clone(), FileOrigin::Outside, FileRole::ImportSource);
                let opts = ImportOptions {
                    handling: Some(if *is_move {
                        Handling::Move
                    } else {
                        Handling::Copy
                    }),
                    title: Some(format!("CLI Import {n}")),
                    started_at: Some(self.now - TimeDelta::minutes(10)),
                    ..ImportOptions::default()
                };
                let mut set = FakeModelProvider::default()
                    .load(&broscribe_core::config::Profile::default())
                    .unwrap();
                if let Ok(outcome) = import_file(&self.env(), &mut set, &src, &opts) {
                    let id = outcome.meeting_id;
                    let dir = self.lib.meeting_dir(&id).unwrap();
                    let m = self.lib.load_meeting(&id).unwrap();
                    let rec = lifecycle::owned_recording_file(&dir, &m);
                    self.track(
                        dir.join(broscribe_core::paths::MEETING_JSON),
                        FileOrigin::ThisVersion,
                        FileRole::MeetingRecord,
                    );
                    if let Some(rec_path) = &rec {
                        self.track(
                            rec_path.clone(),
                            FileOrigin::ThisVersion,
                            FileRole::Recording,
                        );
                    }
                    if *is_move && let Some(tf) = self.files.get_mut(&src) {
                        tf.consumed_by_move = true;
                    }
                    self.meetings.push(MeetingInfo {
                        id,
                        dir,
                        deleted: false,
                        recording_deleted: false,
                    });
                }
            }
            FullAction::CreatePreUpgrade { with_legacy_cache } => {
                if self.meetings.iter().filter(|m| !m.deleted).count() >= 4 {
                    return;
                }
                let n = self.next_id();
                let id = self.lib.new_meeting_id().unwrap();
                let started_at = self.now - TimeDelta::days(10);
                let mut meeting = Meeting::new(id.clone(), Source::Import, started_at);
                meeting.title = Some(format!("Legacy Full {n}"));
                meeting.processing = Processing {
                    status: ProcessingStatus::Done,
                    ..Processing::default()
                };
                let dir = self
                    .lib
                    .write(|tx| {
                        let dir = tx.create_meeting_dir(&meeting)?;
                        let audio_path = dir.join("audio.wav");
                        write_fast_wav(&audio_path, n);
                        let bytes = fs::read(&audio_path).unwrap();
                        let sha = schema::sha256_hex(&bytes);
                        meeting.recording = Some(Recording {
                            state: RecordingState::Available,
                            handling: Handling::Copy,
                            path: PathBuf::from("audio.wav"),
                            original_path: None,
                            sha256: sha,
                            source_sha256: None,
                            sources: Vec::new(),
                            bytes: bytes.len() as u64,
                            retention_override: None,
                            delete_after: None,
                        });
                        tx.save_meeting(&meeting)?;
                        Ok(dir)
                    })
                    .unwrap();
                let lib_store = Store::library(self.lib.root());
                let _ = fs::remove_file(lib_store.file(&Owner::Meeting(id.clone())));
                if let Ok(Some(legacy)) = ledger::migrated_ledger(&self.lib, &dir, &meeting) {
                    lib_store.write(&legacy).unwrap();
                }
                let rec_path = dir.join("audio.wav");
                self.track(
                    dir.join(broscribe_core::paths::MEETING_JSON),
                    FileOrigin::PreUpgrade,
                    FileRole::MeetingRecord,
                );
                self.track(
                    rec_path.clone(),
                    FileOrigin::PreUpgrade,
                    FileRole::Recording,
                );
                if *with_legacy_cache && let Some(rec) = &meeting.recording {
                    let p = ops::playback_cache_path(&self.cache_dir, &rec.sha256);
                    write_fast_wav(&p, n + 1);
                    let _ = Store::cache(&self.cache_dir, self.lib.root()).record(
                        &Owner::Meeting(id.clone()),
                        &p,
                        LedgerKind::PlaybackCache,
                    );
                    self.track(p, FileOrigin::PreUpgrade, FileRole::LegacyPlaybackCache);
                }
                self.meetings.push(MeetingInfo {
                    id,
                    dir,
                    deleted: false,
                    recording_deleted: false,
                });
            }
            FullAction::PlaceOutsideFile { slot, location } => {
                let n = self.next_id();
                let dir = match location {
                    OutsideSpot::MeetingDir => {
                        let active: Vec<&MeetingInfo> = self
                            .meetings
                            .iter()
                            .filter(|m| !m.deleted && m.dir.is_dir())
                            .collect();
                        if active.is_empty() {
                            return;
                        }
                        active[*slot % active.len()].dir.clone()
                    }
                    OutsideSpot::JournalDir => {
                        let active: Vec<&SessionInfo> = self
                            .sessions
                            .iter()
                            .filter(|s| s.journal_dir.is_dir())
                            .collect();
                        if active.is_empty() {
                            return;
                        }
                        active[*slot % active.len()].journal_dir.clone()
                    }
                    OutsideSpot::CacheDir => {
                        let d = self
                            .cache_dir
                            .join(broscribe_core::retention::PLAYBACK_CACHE_DIR);
                        fs::create_dir_all(&d).unwrap();
                        d
                    }
                    OutsideSpot::LibraryRoot => self.lib_root.clone(),
                    OutsideSpot::DataDir => self.data_dir.clone(),
                };
                let p = dir.join(format!("outside-artifact-{n}.txt"));
                fs::write(&p, format!("user outside data {n}\n")).unwrap();
                self.track(p, FileOrigin::Outside, FileRole::OutsideFile);
            }
            FullAction::ReplaceFileSameName { slot, target_audio } => {
                let want_role = if *target_audio {
                    FileRole::Recording
                } else {
                    FileRole::JournalFile
                };
                let candidates: Vec<PathBuf> = self
                    .files
                    .values()
                    .filter(|tf| {
                        tf.role == want_role
                            && !tf.mutated_outside
                            && tf.path.is_file()
                            && tf.path.file_name().and_then(|s| s.to_str())
                                != Some(SESSION_MANIFEST)
                    })
                    .map(|tf| tf.path.clone())
                    .collect();
                if candidates.is_empty() {
                    return;
                }
                let p = candidates[*slot % candidates.len()].clone();
                // Journals tell a new file from the one they made, so replace theirs both ways.
                self.replace_file(&p, *target_audio || self.seq.is_multiple_of(2));
            }
            FullAction::DeleteMeeting { slot } => {
                let candidates: Vec<usize> = self
                    .meetings
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| !m.deleted)
                    .map(|(i, _)| i)
                    .collect();
                if candidates.is_empty() {
                    return;
                }
                let idx = candidates[*slot % candidates.len()];
                let id = self.meetings[idx].id.clone();
                let opts = DeleteOptions {
                    journal_root: self.journal_root.clone(),
                    cache_dir: Some(self.cache_dir.clone()),
                };
                if let Ok(plan) = lifecycle::delete_plan(&self.lib, &self.probe, &opts, &id)
                    && let Some(token) = plan.preview_confirmation.as_deref()
                    && let Ok(report) =
                        lifecycle::confirm_delete_meeting(&self.lib, &self.probe, &opts, &id, token)
                {
                    self.assert_left_in_place(&report.left_in_place, &ctx);
                    if report.state == DeleteState::Deleted {
                        self.meetings[idx].deleted = true;
                        self.meetings[idx].recording_deleted = true;
                    }
                }
            }
            FullAction::DeleteRecording { slot } => {
                let candidates: Vec<usize> = self
                    .meetings
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| !m.deleted && !m.recording_deleted)
                    .map(|(i, _)| i)
                    .collect();
                if candidates.is_empty() {
                    return;
                }
                let idx = candidates[*slot % candidates.len()];
                let id = self.meetings[idx].id.clone();
                let Ok(m) = self.lib.load_meeting(&id) else {
                    return;
                };
                if let Ok((_, Some(preview))) = retention::explain_delete_now(
                    &self.lib,
                    &self.config,
                    &self.probe,
                    m,
                    Locations {
                        cache_dir: Some(&self.cache_dir),
                        journal_root: Some(&self.journal_root),
                    },
                ) {
                    let opts = RetentionOptions {
                        delete_now: true,
                        expected_removal: Some(preview.digest),
                        dry_run: false,
                        meetings: Some(vec![id]),
                        cache_dir: Some(self.cache_dir.clone()),
                        journal_root: Some(self.journal_root.clone()),
                        now: Some(self.now),
                    };
                    if let Ok(report) =
                        retention::apply(&self.lib, &self.config, &self.probe, &opts)
                    {
                        for d in &report.deleted {
                            self.assert_left_in_place(&d.left_in_place, &ctx);
                            if d.recording_outcome == RecordingOutcome::Removed {
                                self.meetings[idx].recording_deleted = true;
                            }
                        }
                    }
                }
            }
            FullAction::DiscardSession { slot } => {
                let candidates: Vec<usize> = self
                    .sessions
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| !s.discarded)
                    .map(|(i, _)| i)
                    .collect();
                if candidates.is_empty() {
                    return;
                }
                let idx = candidates[*slot % candidates.len()];
                let sid = self.sessions[idx].session_id.clone();
                if lifecycle::write_discard_intent(&self.journal_root, &sid).is_err() {
                    return;
                }
                let opts = DeleteOptions {
                    journal_root: self.journal_root.clone(),
                    cache_dir: Some(self.cache_dir.clone()),
                };
                if let Ok(report) = lifecycle::discard_session(
                    &self.lib,
                    &self.probe,
                    &opts,
                    &sid,
                    CaptureOwnership::NoneRunning,
                ) {
                    self.assert_left_in_place(&report.left_in_place, &ctx);
                    if report.complete && report.saved_meeting.is_none() {
                        self.sessions[idx].discarded = true;
                    }
                }
            }
            FullAction::PrepareAudio { slot } => {
                let candidates: Vec<usize> = self
                    .meetings
                    .iter()
                    .enumerate()
                    .filter(|(_, m)| !m.deleted && !m.recording_deleted)
                    .map(|(i, _)| i)
                    .collect();
                if candidates.is_empty() {
                    return;
                }
                let idx = candidates[*slot % candidates.len()];
                let id = self.meetings[idx].id.clone();
                let Ok(m) = self.lib.load_meeting(&id) else {
                    return;
                };
                let Some(rec) = m
                    .recording
                    .as_ref()
                    .filter(|r| r.state == RecordingState::Available)
                else {
                    return;
                };
                if ops::enqueue_playback_cache(&self.lib, &id, &rec.sha256).is_err() {
                    return;
                }
                let opts = WorkerOptions::new(
                    self.cache_dir.clone(),
                    self.encoder.clone(),
                    self.data_dir.clone(),
                    self.secrets.clone(),
                    Arc::new(UnsupportedCalendarAuthority),
                );
                let provider = FakeModelProvider::default();
                let mut noop = |_ev: &broscribe_pipeline::worker::WorkerEvent| {};
                if let Ok(summary) = work_queue(&self.env(), &provider, &opts, &mut noop) {
                    self.reconcile_worker_summary(&summary);
                }
                if let Ok(Some(cache_path)) =
                    ops::ready_playback_cache(&self.lib, &self.cache_dir, &id, &rec.sha256)
                {
                    self.track(cache_path, FileOrigin::ThisVersion, FileRole::PlaybackCache);
                }
            }
            FullAction::RunStorageRule { delete_immediately } => {
                self.config.retention = if *delete_immediately {
                    Retention::DeleteImmediately {
                        wait_until_named: false,
                    }
                } else {
                    Retention::KeepForever
                };
                self.config.save(&self.data_dir).unwrap();
                let opts = RetentionOptions {
                    delete_now: false,
                    expected_removal: None,
                    dry_run: false,
                    meetings: None,
                    cache_dir: Some(self.cache_dir.clone()),
                    journal_root: Some(self.journal_root.clone()),
                    now: Some(self.now),
                };
                if let Ok(report) =
                    retention::apply_current(&self.lib, &self.data_dir, &self.probe, &opts)
                {
                    for d in &report.deleted {
                        self.assert_left_in_place(&d.left_in_place, &ctx);
                        if d.recording_outcome == RecordingOutcome::Removed
                            && let Some(m) = self.meetings.iter_mut().find(|m| m.id == d.meeting_id)
                        {
                            m.recording_deleted = true;
                        }
                    }
                }
            }
            FullAction::StartupSweep { advance_hours } => {
                self.now += TimeDelta::hours(*advance_hours);
                broscribe_integrations::sweep_profile_caches_at(
                    &self.lib,
                    &self.data_dir,
                    &self.cache_dir,
                    self.now,
                );
            }
            FullAction::RestartAgentRecovery => self.act_restart_agent_recovery(&ctx),
            FullAction::UninstallRemoveDataInCopy { discard_unsaved } => {
                self.act_uninstall_remove_data_in_copy(*discard_unsaved, &ctx);
            }
        }
        self.assert_property_1(&ctx);
    }
}

#[test]
fn saved_recording_with_retained_journal_does_not_resurface_after_discard() {
    let mut h = FullHarness::new();
    let actions = [
        FullAction::RecordCrashedUnfinished,
        FullAction::RestartAgentRecovery,
        FullAction::PlaceOutsideFile {
            slot: 0,
            location: OutsideSpot::JournalDir,
        },
        FullAction::RecordAndSave,
        FullAction::DeleteMeeting { slot: 0 },
        FullAction::DiscardSession { slot: 0 },
    ];
    for (step, action) in actions.iter().enumerate() {
        h.execute(action, step);
    }
    let session = &h.sessions[0];
    let meeting = session.saved_meeting.as_ref().unwrap();
    assert!(h.meetings.iter().any(|m| &m.id == meeting && m.deleted));
    assert!(lifecycle::retained_journal_is_finished(&session.journal_dir).unwrap());
    assert!(lifecycle::has_discard_intent(
        &h.journal_root,
        &session.session_id
    ));
    h.act_restart_agent_recovery("saved journal with stale discard");
    h.assert_property_1("after restart");
}

proptest! {
    #![proptest_config(proptest_config(12, 128))]

    /// Full-stack state-machine property test including real `broscribed::Daemon` restart
    /// startup recovery and real `broscribe uninstall --remove-data` in isolated copies.
    #[test]
    fn prop_daemon_restart_and_uninstall_state_machine(
        actions in prop::collection::vec(arb_full_action(), 5..=30)
    ) {
        let mut h = FullHarness::new();
        for (i, action) in actions.iter().enumerate() {
            h.execute(action, i);
        }
        // Always finish with an agent restart recovery and an isolated uninstall --remove-data check.
        h.act_restart_agent_recovery("final-restart");
        // Asks to discard when it has to, so every case ends with a real removal.
        h.act_uninstall_remove_data_in_copy(h.journals_hold_audio(), "final-uninstall-copy");
        h.assert_property_1("final-check");
    }
}

proptest! {
    #![proptest_config(proptest_config(16, 256))]

    /// Focused Property 6: real `broscribed::Daemon::finish_startup()` across arbitrary mixes
    /// of saved recordings, crashed unfinished journals, stopped unqueued journals, discarded
    /// journals and corrupt journals never reverts a saved recording to unsaved and never loses
    /// an unsaved recording.
    #[test]
    fn prop_daemon_startup_recovery_never_loses_or_reverts_recordings(
        saved_count in 0usize..=2,
        crashed_count in 0usize..=2,
        stopped_count in 0usize..=2,
        discarded_count in 0usize..=1,
        corrupt_count in 0usize..=1,
        restarts in 1usize..=3,
    ) {
        let mut h = FullHarness::new();
        for _ in 0..saved_count {
            h.act_record_and_save();
        }
        for _ in 0..crashed_count {
            let (sid, dir) = h.create_journal(false);
            h.sessions.push(SessionInfo {
                session_id: sid,
                journal_dir: dir,
                saved_meeting: None,
                discarded: false,
                corrupt_manifest: false,
            });
        }
        for _ in 0..stopped_count {
            let (sid, dir) = h.create_journal(true);
            h.sessions.push(SessionInfo {
                session_id: sid,
                journal_dir: dir,
                saved_meeting: None,
                discarded: false,
                corrupt_manifest: false,
            });
        }
        for _ in 0..discarded_count {
            let (sid, dir) = h.create_journal(true);
            lifecycle::write_discard_intent(&h.journal_root, &sid).unwrap();
            h.sessions.push(SessionInfo {
                session_id: sid,
                journal_dir: dir,
                saved_meeting: None,
                discarded: true,
                corrupt_manifest: false,
            });
        }
        for i in 0..corrupt_count {
            let sid = format!("corrupt-sess-{i}");
            let dir = h.journal_root.join(&sid);
            fs::create_dir_all(&dir).unwrap();
            let manifest = dir.join(SESSION_MANIFEST);
            fs::write(&manifest, b"{corrupt manifest").unwrap();
            h.track(manifest, FileOrigin::Outside, FileRole::OutsideFile);
            h.sessions.push(SessionInfo {
                session_id: sid,
                journal_dir: dir,
                saved_meeting: None,
                discarded: false,
                corrupt_manifest: true,
            });
        }

        for r in 0..restarts {
            h.act_restart_agent_recovery(&format!("restart-{r}"));
            h.assert_property_1(&format!("restart-{r}"));
        }
    }
}

/// Focused Property 1 & 2 for `uninstall --remove-data` in a copy: outside files in
/// data dir, cache dir, journal dir, and library dir (plus pre-upgrade meetings and
/// replaced journal chunks) are never removed, truncated, moved or overwritten.
/// Every journal state runs with and without `--discard-unsaved`.
#[test]
fn prop_uninstall_remove_data_preserves_every_outside_and_changed_file() {
    type InPlace = bool;
    #[derive(Clone, Copy, Debug)]
    enum Unsaved {
        Nothing,
        Intact,
        Replaced(Track, InPlace),
    }
    let journals = [
        Unsaved::Nothing,
        Unsaved::Intact,
        Unsaved::Replaced(Track::Mic, false),
        Unsaved::Replaced(Track::System, true),
    ];
    for (journal, discard_unsaved) in journals.into_iter().flat_map(|j| [(j, false), (j, true)]) {
        let ctx = format!("uninstall with {journal:?}");
        // The eight runs share one case budget, and a failure prints its whole input.
        let config = proptest_config(16, 256);
        let config = ProptestConfig {
            cases: config.cases.div_ceil(8),
            failure_persistence: None,
            ..config
        };
        let run = |[
            outside_in_data,
            outside_in_cache,
            outside_in_journal,
            outside_in_library,
            has_pre_upgrade,
        ]: [bool; 5]| {
            let mut h = FullHarness::new();
            if has_pre_upgrade {
                h.execute(
                    &FullAction::CreatePreUpgrade {
                        with_legacy_cache: true,
                    },
                    0,
                );
            }
            let mut chunks = Vec::new();
            if !matches!(journal, Unsaved::Nothing) {
                // A stopped recording: its chunks are marked, so uninstall can delete them.
                h.execute(&FullAction::RecordStoppedUnqueued, 1);
                let dir = h.sessions[0].journal_dir.clone();
                chunks = Track::ALL
                    .map(|track| (track, dir.join(track.as_str()).join("000000.f32")))
                    .to_vec();
                if let Unsaved::Replaced(track, in_place) = journal {
                    h.replace_file(&dir.join(track.as_str()).join("000000.f32"), in_place);
                }
                if outside_in_journal {
                    h.execute(
                        &FullAction::PlaceOutsideFile {
                            slot: 0,
                            location: OutsideSpot::JournalDir,
                        },
                        3,
                    );
                }
            }
            if outside_in_data {
                h.execute(
                    &FullAction::PlaceOutsideFile {
                        slot: 0,
                        location: OutsideSpot::DataDir,
                    },
                    4,
                );
            }
            if outside_in_cache {
                h.execute(
                    &FullAction::PlaceOutsideFile {
                        slot: 0,
                        location: OutsideSpot::CacheDir,
                    },
                    5,
                );
            }
            if outside_in_library {
                h.execute(
                    &FullAction::PlaceOutsideFile {
                        slot: 0,
                        location: OutsideSpot::LibraryRoot,
                    },
                    6,
                );
            }

            let copy = h.act_uninstall_remove_data_in_copy(discard_unsaved, &ctx);
            for (track, chunk) in &chunks {
                let replaced = matches!(journal, Unsaved::Replaced(t, _) if t == *track);
                assert_eq!(
                    copy.path_of(chunk).unwrap().exists(),
                    replaced || !discard_unsaved,
                    "{ctx}, discard_unsaved={discard_unsaved}: {track:?} chunk"
                );
            }
            Ok(())
        };
        proptest::test_runner::TestRunner::new(config)
            .run(&any::<[bool; 5]>(), run)
            .unwrap_or_else(|e| panic!("{ctx}, discard_unsaved={discard_unsaved}: {e}"));
    }
}

/// Minimal fixed regression for Property 1 failure found by `prop_daemon_restart_and_uninstall_state_machine`:
/// Overwriting a crashed/open journal chunk (`mic/000000.f32`) in place under the same name
/// (preserving the inode's `dev:ino` `file_identity`) with non-4-byte-aligned outside bytes
/// causes `broscribed::Daemon::finish_startup()` -> `journal::recover_orphans` -> `journal::recover`
/// (`crates/broscribe-capture/src/journal.rs:624-633`, `created_chunk` at `678-692`) to truncate
/// the outside file (`file.set_len(len - len % 4)`) and stamp it with a fresh `chunk.mark`.
#[test]
fn known_inplace_overwritten_open_chunk_truncated_by_startup_recovery() {
    let mut h = FullHarness::new();
    let (sid, dir) = h.create_journal(false);
    h.sessions.push(SessionInfo {
        session_id: sid,
        journal_dir: dir.clone(),
        saved_meeting: None,
        discarded: false,
        corrupt_manifest: false,
    });
    let chunk = dir.join("mic").join("000000.f32");
    let outside_bytes = b"replaced-by-outside-1\n"; // 22 bytes (not divisible by 4)
    assert_eq!(outside_bytes.len(), 22);
    // Overwrite in place (O_TRUNC, preserving inode file_identity).
    fs::write(&chunk, outside_bytes).unwrap();
    let system = dir.join("system").join("000000.f32");
    let same_len = vec![0x5a; fs::metadata(&system).unwrap().len() as usize];
    fs::write(&system, &same_len).unwrap();
    let expected = (
        schema::sha256_hex(outside_bytes),
        outside_bytes.len() as u64,
    );

    h.act_restart_agent_recovery("inplace-overwrite-recovery");

    let m = journal::load_manifest(&dir).unwrap();
    assert!(!m.mic.chunks[0].owned && m.mic.chunks[0].mark.is_none());
    assert!(!m.system.chunks[0].owned && m.system.chunks[0].mark.is_none());
    assert_eq!(fs::read(system).unwrap(), same_len);
    assert_eq!(
        sha256_file(&chunk),
        Some(expected),
        "Property 1 violated: startup recovery truncated in-place-overwritten outside chunk {chunk:?}"
    );
}

/// Minimal fixed regression for Property 1 failure found by
/// `prop_uninstall_remove_data_preserves_every_outside_and_changed_file`:
/// Running `uninstall --remove-data --discard-unsaved --yes` removes a journal chunk
/// (`mic/000000.f32`) that was replaced under the same name (even via unlink+recreate with a
/// new inode), because `profile_cleanup.json` (`journal/*/mic/=.f32`) matches purely by filename
/// without checking `session.json` chunk ownership or content marks.
#[test]
fn known_uninstall_discard_unsaved_deletes_replaced_journal_chunk() {
    let mut h = FullHarness::new();
    let (sid, dir) = h.create_journal(true);
    h.sessions.push(SessionInfo {
        session_id: sid,
        journal_dir: dir.clone(),
        saved_meeting: None,
        discarded: false,
        corrupt_manifest: false,
    });
    let chunk = dir.join("mic").join("000000.f32");
    h.replace_file(&chunk, false);

    let copy = h.act_uninstall_remove_data_in_copy(true, "replaced mic chunk");
    // The untouched track shows that this run could delete chunks at all.
    assert!(copy.path_of(&chunk).unwrap().is_file());
    assert!(
        !copy
            .path_of(&dir.join("system/000000.f32"))
            .unwrap()
            .exists()
    );
}

#[test]
#[should_panic(expected = "uninstall gave no report")]
fn uninstall_error_does_not_count_as_a_report() {
    let home = tempfile::tempdir().unwrap();
    let (code, error) = run_cli_json(&isolated_cli_deps(home.path()), &["uninstall", "--bogus"]);
    uninstall_refused(code, &error, false);
}
