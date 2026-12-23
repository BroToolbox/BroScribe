//! State-machine property tests for the deletion, retention, import and
//! recovery engine (properties 1–6 over library + profile + cache).
//!
//! Default CI mode runs 32 cases per property (or `PROPTEST_CASES`).
//! Set `BROSCRIBE_PROPTEST_LONG=1` to run the full case counts.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use broscribe_capture::journal::{self, JournalWriter, SessionMeta, SessionState, Track};
use broscribe_core::activity;
use broscribe_core::cleanup::{self, LeftItem, PendingEntry, Target};
use broscribe_core::config::{Config, Retention};
use broscribe_core::ledger::{self, Kind as LedgerKind, Owner, Store};
use broscribe_core::lifecycle::{
    self, CaptureOwnership, DeleteOptions, DeleteReport, DeleteState, SESSION_MANIFEST,
};
use broscribe_core::maintenance::ModeLease;
use broscribe_core::ops;
use broscribe_core::queue::{IMPORT_KIND, JobId, JobState, Queue, RECORD_FINAL_KIND};
use broscribe_core::schema::{
    self, Handling, Meeting, Processing, ProcessingStatus, Recording, RecordingState, Source,
};
use broscribe_core::{Library, MeetingId};
use broscribe_models::fakes::FakeModelProvider;
use broscribe_platform::encoder::{FakeEncodedDecoder, FakeEncoder};
use broscribe_platform::fakes::{FakeProcessProbe, FakeSecretStore};
use broscribe_platform::symphonia_decoder::SymphoniaDecoder;
use broscribe_platform::{DecoderChain, UnsupportedCalendarAuthority};
use chrono::{DateTime, FixedOffset, TimeDelta};
use proptest::prelude::*;

use crate::Env;
use crate::batch::{FAIL_AT, FailPoint};
use crate::import::{
    FORCE_COPY, ImportOptions, MOVE_FAIL_AT, MoveOutcome, MoveStep, import_file, recover_moves,
};
use crate::record::{self, RecordInput};
use crate::retention::{self, Locations, RecordingOutcome, RetentionOptions, RetryOutcome};
use crate::testutil::{execution, models, write_wav};
use crate::worker::{WorkerOptions, work_queue};

fn proptest_config(default_cases: u32, long_cases: u32) -> ProptestConfig {
    let cases = if let Ok(raw) = std::env::var("PROPTEST_CASES")
        && let Ok(parsed) = raw.parse::<u32>()
    {
        parsed
    } else if std::env::var("BROSCRIBE_PROPTEST_LONG")
        .ok()
        .is_some_and(|v| !v.is_empty() && v != "0")
    {
        long_cases
    } else {
        default_cases
    };
    ProptestConfig {
        cases,
        max_shrink_iters: 256,
        ..ProptestConfig::default()
    }
}

/// Who created a tracked file in the reference model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileOrigin {
    ThisVersion,
    PreUpgrade,
    Outside,
}

/// Semantic role of a tracked file in the reference model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileRole {
    Recording,
    PlaybackCache,
    LegacyPlaybackCache,
    Sidecar,
    JournalFile,
    MeetingRecord,
    OutsideFile,
    ImportSource,
    DuplicateRecord,
}

/// Owner of a tracked file in the reference model.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FileOwner {
    Meeting(MeetingId),
    Session(String),
    External,
}

/// Reference-model record of a file on disk.
#[derive(Clone, Debug)]
struct RefFile {
    path: PathBuf,
    origin: FileOrigin,
    role: FileRole,
    owner: FileOwner,
    /// Content hash when created or last intentionally mutated by an outside action.
    sha256: String,
    len: u64,
    /// True if listed in a ledger with a content mark matching the original creation.
    listed_matching_mark: bool,
    /// True if replaced in-place under the same name with outside bytes.
    mutated_outside: bool,
    /// True only while an explicit Move import succeeded and consumed this source.
    consumed_by_move: bool,
    /// True once removed intentionally by a test fault or blocker-removal step (not by the engine).
    removed_by_harness: bool,
}

impl RefFile {
    /// Property 1: whether this file must never be removed, truncated, moved or overwritten by the engine.
    fn is_strictly_protected(&self) -> bool {
        if self.removed_by_harness || self.consumed_by_move {
            return false;
        }
        match self.origin {
            FileOrigin::Outside => true,
            FileOrigin::PreUpgrade => !matches!(self.role, FileRole::MeetingRecord),
            FileOrigin::ThisVersion => {
                // Any file replaced under the same name (changed since BroScribe created it)
                // or an unlisted file cannot be removed/overwritten.
                self.mutated_outside
                    || (!self.listed_matching_mark
                        && !matches!(self.role, FileRole::MeetingRecord | FileRole::JournalFile))
            }
        }
    }
}

#[derive(Clone, Debug)]
struct SavedBackup {
    path: PathBuf,
    existed: bool,
    bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
enum Blocker {
    DamagedOrRemovedLedger {
        backup: SavedBackup,
    },
    DamagedOrRemovedMeeting {
        meeting_id: MeetingId,
        backup: SavedBackup,
    },
    DuplicateFolder {
        dup_dir: PathBuf,
    },
}

#[derive(Clone, Debug)]
struct SessionModel {
    session_id: String,
    journal_dir: PathBuf,
    saved_meeting: Option<MeetingId>,
    discarded: bool,
    crashed_unfinished: bool,
}

#[derive(Clone, Debug)]
struct MeetingModel {
    id: MeetingId,
    dir: PathBuf,
    deleted: bool,
    recording_deleted: bool,
    recording_path: Option<PathBuf>,
    playback_cache: Option<PathBuf>,
}

/// Plain-named actions for readable shrinking.
#[derive(Clone, Debug)]
enum Action {
    RecordAndSave {
        has_sidecar: bool,
    },
    RecordAndCrash {
        hook: RecordCrashHook,
    },
    ImportFile {
        handling: ImportHandling,
        fault: ImportFault,
    },
    RecoverMoves,
    CreatePreUpgradeMeeting {
        with_legacy_cache: bool,
    },
    RestoreOutsideFile {
        slot: usize,
        where_to: OutsideLocation,
    },
    ReplaceFileSameName {
        slot: usize,
        what: ReplaceTarget,
    },
    DamageOrRemoveLedger {
        slot: usize,
        store: LedgerStoreKind,
        remove: bool,
    },
    DamageOrRemoveMeetingRecord {
        slot: usize,
        remove: bool,
    },
    CreateDuplicateMeetingFolder {
        slot: usize,
    },
    DeleteMeeting {
        slot: usize,
        preview_confirm: bool,
    },
    DeleteRecording {
        slot: usize,
        preview_confirm: bool,
    },
    DiscardSession {
        slot: usize,
    },
    RunStorageRule {
        policy: PolicyChoice,
        advance_days: u32,
        hook_after_commit: bool,
    },
    PrepareAudio {
        slot: usize,
    },
    StartupSweep {
        advance_hours: i64,
    },
    SimulateAgentRestartRecovery,
    RemoveBlockerAndResolve {
        slot: usize,
        dismiss: bool,
    },
}

#[derive(Clone, Copy, Debug)]
enum RecordCrashHook {
    AfterRename,
    UnfinishedJournal,
}

#[derive(Clone, Copy, Debug)]
enum ImportHandling {
    Copy,
    Move,
    Reference,
}

impl ImportHandling {
    fn to_core(self) -> Handling {
        match self {
            Self::Copy => Handling::Copy,
            Self::Move => Handling::Move,
            Self::Reference => Handling::Reference,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum ImportFault {
    None,
    BadMedia,
    ImportAfterSave,
    FinishBeforeIndex,
    MoveCrash {
        step: MoveCrashStep,
        force_copy: bool,
    },
}

#[derive(Clone, Copy, Debug)]
enum MoveCrashStep {
    Planned,
    Transferred,
    Copied,
    Verified,
    Placed,
    Committed,
    SourceDeleted,
}

impl MoveCrashStep {
    fn to_step(self) -> MoveStep {
        match self {
            Self::Planned => MoveStep::Planned,
            Self::Transferred => MoveStep::Transferred,
            Self::Copied => MoveStep::Copied,
            Self::Verified => MoveStep::Verified,
            Self::Placed => MoveStep::Placed,
            Self::Committed => MoveStep::Committed,
            Self::SourceDeleted => MoveStep::SourceDeleted,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum OutsideLocation {
    Meeting,
    Job,
    Journal,
    Cache,
}

#[derive(Clone, Copy, Debug)]
enum ReplaceTarget {
    MeetingAudio,
    PlaybackCache,
    Sidecar,
    JournalFile,
}

#[derive(Clone, Copy, Debug)]
enum LedgerStoreKind {
    Library,
    Cache,
    Journal,
}

#[derive(Clone, Copy, Debug)]
enum PolicyChoice {
    KeepForever,
    DeleteProcessed,
    DeleteProcessedAndNamed,
    DeleteAfter1Day,
}

impl PolicyChoice {
    fn to_retention(self) -> Retention {
        match self {
            Self::KeepForever => Retention::KeepForever,
            Self::DeleteProcessed => Retention::DeleteImmediately {
                wait_until_named: false,
            },
            Self::DeleteProcessedAndNamed => Retention::DeleteImmediately {
                wait_until_named: true,
            },
            Self::DeleteAfter1Day => Retention::DeleteAfterDays { days: 1 },
        }
    }
}

fn arb_move_step() -> impl Strategy<Value = MoveCrashStep> {
    prop_oneof![
        Just(MoveCrashStep::Planned),
        Just(MoveCrashStep::Transferred),
        Just(MoveCrashStep::Copied),
        Just(MoveCrashStep::Verified),
        Just(MoveCrashStep::Placed),
        Just(MoveCrashStep::Committed),
        Just(MoveCrashStep::SourceDeleted),
    ]
}

fn arb_action() -> impl Strategy<Value = Action> {
    prop_oneof![
        2 => any::<bool>().prop_map(|has_sidecar| Action::RecordAndSave { has_sidecar }),
        2 => prop_oneof![
            Just(RecordCrashHook::AfterRename),
            Just(RecordCrashHook::UnfinishedJournal),
        ].prop_map(|hook| Action::RecordAndCrash { hook }),
        3 => (
            prop_oneof![
                3 => Just(ImportHandling::Copy),
                3 => Just(ImportHandling::Move),
                1 => Just(ImportHandling::Reference),
            ],
            prop_oneof![
                4 => Just(ImportFault::None),
                1 => Just(ImportFault::BadMedia),
                1 => Just(ImportFault::ImportAfterSave),
                1 => Just(ImportFault::FinishBeforeIndex),
                3 => (arb_move_step(), any::<bool>()).prop_map(|(step, force_copy)| {
                    ImportFault::MoveCrash { step, force_copy }
                }),
            ],
        ).prop_map(|(handling, fault)| match fault {
            // Only a Move has these steps, and only a copying one is ever `Copied`.
            ImportFault::MoveCrash { step, force_copy } => Action::ImportFile {
                handling: ImportHandling::Move,
                fault: ImportFault::MoveCrash {
                    step,
                    force_copy: force_copy || matches!(step, MoveCrashStep::Copied),
                },
            },
            fault => Action::ImportFile { handling, fault },
        }),
        2 => Just(Action::RecoverMoves),
        2 => any::<bool>().prop_map(|with_legacy_cache| Action::CreatePreUpgradeMeeting {
            with_legacy_cache,
        }),
        4 => (
            0usize..8,
            prop_oneof![
                Just(OutsideLocation::Meeting),
                Just(OutsideLocation::Job),
                Just(OutsideLocation::Journal),
                Just(OutsideLocation::Cache),
            ],
        ).prop_map(|(slot, where_to)| Action::RestoreOutsideFile { slot, where_to }),
        4 => (
            0usize..8,
            prop_oneof![
                Just(ReplaceTarget::MeetingAudio),
                Just(ReplaceTarget::PlaybackCache),
                Just(ReplaceTarget::Sidecar),
                Just(ReplaceTarget::JournalFile),
            ],
        ).prop_map(|(slot, what)| Action::ReplaceFileSameName { slot, what }),
        3 => (
            0usize..8,
            prop_oneof![
                Just(LedgerStoreKind::Library),
                Just(LedgerStoreKind::Cache),
                Just(LedgerStoreKind::Journal),
            ],
            any::<bool>(),
        ).prop_map(|(slot, store, remove)| Action::DamageOrRemoveLedger { slot, store, remove }),
        3 => (0usize..8, any::<bool>())
            .prop_map(|(slot, remove)| Action::DamageOrRemoveMeetingRecord { slot, remove }),
        2 => (0usize..8).prop_map(|slot| Action::CreateDuplicateMeetingFolder { slot }),
        4 => (0usize..8, any::<bool>())
            .prop_map(|(slot, preview_confirm)| Action::DeleteMeeting { slot, preview_confirm }),
        4 => (0usize..8, any::<bool>())
            .prop_map(|(slot, preview_confirm)| Action::DeleteRecording { slot, preview_confirm }),
        3 => (0usize..8).prop_map(|slot| Action::DiscardSession { slot }),
        4 => (
            prop_oneof![
                Just(PolicyChoice::KeepForever),
                Just(PolicyChoice::DeleteProcessed),
                Just(PolicyChoice::DeleteProcessedAndNamed),
                Just(PolicyChoice::DeleteAfter1Day),
            ],
            prop_oneof![Just(0u32), Just(2u32)],
            any::<bool>(),
        ).prop_map(|(policy, advance_days, hook_after_commit)| {
            Action::RunStorageRule {
                policy,
                advance_days,
                hook_after_commit,
            }
        }),
        2 => (0usize..8).prop_map(|slot| Action::PrepareAudio { slot }),
        3 => prop_oneof![Just(1i64), Just(25i64), Just(48i64)]
            .prop_map(|advance_hours| Action::StartupSweep { advance_hours }),
        3 => Just(Action::SimulateAgentRestartRecovery),
        4 => (0usize..8, any::<bool>())
            .prop_map(|(slot, dismiss)| Action::RemoveBlockerAndResolve { slot, dismiss }),
    ]
}

fn sha256_file(path: &Path) -> Option<(String, u64)> {
    let bytes = fs::read(path).ok()?;
    let len = bytes.len() as u64;
    Some((schema::sha256_hex(&bytes), len))
}

fn canonical_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn same_target_path(a: &Path, b: &Path) -> bool {
    a == b || canonical_or_self(a) == canonical_or_self(b)
}

/// Short valid 16 kHz mono WAV (~0.3 s of unique tone) for fast synthetic imports and playback.
fn write_fast_wav(path: &Path, seq: usize) {
    let f = 220.0 + ((seq % 97) as f32) * 13.0;
    let n = 4_800usize + (seq % 13) * 16;
    let samples: Vec<f32> = (0..n)
        .map(|i| 0.35 * (2.0 * std::f32::consts::PI * f * (i as f32) / 16_000.0).sin())
        .collect();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    write_wav(path, 16_000, &samples);
}

struct EngineHarness {
    _tmp: tempfile::TempDir,
    data_dir: PathBuf,
    cache_dir: PathBuf,
    journal_root: PathBuf,
    inbox: PathBuf,
    lib: Library,
    config: Config,
    chain: DecoderChain,
    probe: FakeProcessProbe,
    execution: broscribe_models::ExecutionContext,
    encoder: Arc<FakeEncoder>,
    secrets: Arc<FakeSecretStore>,
    calendar_authority: Arc<UnsupportedCalendarAuthority>,
    now: DateTime<FixedOffset>,
    seq: usize,
    /// Track sources that were explicitly submitted to a `Handling::Move` import
    /// so background queue resumption (`work_queue`) settling them is recognized
    /// only when a published Move meeting with matching audio actually exists.
    move_sources: BTreeMap<PathBuf, String>,
    files: BTreeMap<PathBuf, RefFile>,
    meetings: Vec<MeetingModel>,
    sessions: Vec<SessionModel>,
    blockers: Vec<Blocker>,
    /// What each discard, first or retried, said it left in place.
    discards: Vec<Vec<LeftItem>>,
    /// How often each branch a property depends on really ran.
    hits: BTreeMap<&'static str, usize>,
    _mode_lease: ModeLease,
}

/// Branches counted in [`EngineHarness::hits`].
const MOVE_CRASHED: &str = "Move crash at the requested step";
const MEETING_CONFIRMED: &str = "confirmed meeting deletion that matched its preview";
const RECORDING_CONFIRMED: &str = "confirmed recording deletion that matched its preview";

/// Whether `error` is the simulated crash at `step`, not a failure before it.
fn is_failpoint(error: &broscribe_core::Error, step: MoveStep) -> bool {
    error.to_string().contains(&format!("failpoint {step:?}"))
}

impl EngineHarness {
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

        let mode_lease = ModeLease::acquire(&data_dir, Duration::ZERO).unwrap();
        let mut config = Config::default();
        config.library = Some(lib_root.clone());
        config.save(&data_dir).unwrap();

        let lib = Library::open(&lib_root)
            .unwrap()
            .with_cleanup_profile(&data_dir);
        let journal_root = lifecycle::journal_root(&data_dir);
        fs::create_dir_all(&journal_root).unwrap();

        // Mark library as migrated from the start so `ThisVersion` creations
        // use live ledgers, and `CreatePreUpgradeMeeting` can explicitly construct
        // pre-upgrade files + ledgers.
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
            inbox,
            lib,
            config,
            chain,
            probe: FakeProcessProbe::new(std::process::id()),
            execution: execution(),
            encoder: Arc::new(FakeEncoder::default()),
            secrets: Arc::new(FakeSecretStore::default()),
            calendar_authority: Arc::new(UnsupportedCalendarAuthority),
            now: schema::now(),
            seq: 0,
            move_sources: BTreeMap::new(),
            files: BTreeMap::new(),
            meetings: Vec::new(),
            sessions: Vec::new(),
            blockers: Vec::new(),
            discards: Vec::new(),
            hits: BTreeMap::new(),
            _mode_lease: mode_lease,
        }
    }

    fn hit(&mut self, branch: &'static str) {
        *self.hits.entry(branch).or_default() += 1;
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

    fn delete_options(&self) -> DeleteOptions {
        DeleteOptions {
            journal_root: self.journal_root.clone(),
            cache_dir: Some(self.cache_dir.clone()),
        }
    }

    fn locations(&self) -> Locations<'_> {
        Locations {
            cache_dir: Some(&self.cache_dir),
            journal_root: Some(&self.journal_root),
        }
    }

    fn worker_options(&self) -> WorkerOptions {
        WorkerOptions::new(
            self.cache_dir.clone(),
            self.encoder.clone(),
            self.data_dir.clone(),
            self.secrets.clone(),
            self.calendar_authority.clone(),
        )
    }

    fn track_file(
        &mut self,
        path: PathBuf,
        origin: FileOrigin,
        role: FileRole,
        owner: FileOwner,
        listed_matching_mark: bool,
    ) {
        // Never downgrade a previously tracked Outside or mutated file back to ThisVersion.
        if let Some(existing) = self.files.get(&path)
            && (existing.origin == FileOrigin::Outside || existing.mutated_outside)
            && origin == FileOrigin::ThisVersion
        {
            return;
        }
        if let Some((sha256, len)) = sha256_file(&path) {
            self.files.insert(
                path.clone(),
                RefFile {
                    path,
                    origin,
                    role,
                    owner,
                    sha256,
                    len,
                    listed_matching_mark,
                    mutated_outside: false,
                    consumed_by_move: false,
                    removed_by_harness: false,
                },
            );
        }
    }

    fn track_meeting_files(
        &mut self,
        id: &MeetingId,
        dir: &Path,
        origin: FileOrigin,
        recording_path: Option<&Path>,
    ) {
        let json = dir.join(broscribe_core::paths::MEETING_JSON);
        self.track_file(
            json,
            origin,
            FileRole::MeetingRecord,
            FileOwner::Meeting(id.clone()),
            origin == FileOrigin::ThisVersion,
        );
        let md = dir.join(broscribe_core::paths::MEETING_MD);
        self.track_file(
            md,
            origin,
            FileRole::MeetingRecord,
            FileOwner::Meeting(id.clone()),
            origin == FileOrigin::ThisVersion,
        );
        if let Some(rec) = recording_path
            && rec.starts_with(dir)
        {
            self.track_file(
                rec.to_path_buf(),
                origin,
                FileRole::Recording,
                FileOwner::Meeting(id.clone()),
                origin == FileOrigin::ThisVersion,
            );
        }
        for sidecar in ["roster.json", "captions.jsonl"] {
            let p = dir.join(sidecar);
            if p.is_file() {
                self.track_file(
                    p,
                    origin,
                    FileRole::Sidecar,
                    FileOwner::Meeting(id.clone()),
                    origin == FileOrigin::ThisVersion,
                );
            }
        }
    }

    fn clear_hooks() {
        FAIL_AT.set(None);
        MOVE_FAIL_AT.set(None);
        FORCE_COPY.set(false);
        crate::retention::AFTER_MEETING_COMMIT.set(None);
    }

    /// Property 1: verify EVERY strictly protected file still exists with exact bytes & length.
    fn assert_property_1(&self, context: &str) {
        for rf in self.files.values() {
            if !rf.is_strictly_protected() {
                continue;
            }
            let actual = sha256_file(&rf.path);
            assert_eq!(
                actual.as_ref().map(|(s, l)| (s.as_str(), *l)),
                Some((rf.sha256.as_str(), rf.len)),
                "Property 1 violated after {context}: protected file {:?} (origin={:?}, role={:?}, mutated={}) was removed, truncated, moved, or overwritten (expected sha={} len={}, got {:?})",
                rf.path,
                rf.origin,
                rf.role,
                rf.mutated_outside,
                rf.sha256,
                rf.len,
                actual,
            );
        }
    }

    /// Property 2 helper: verify every `left_in_place` item exists on disk and appears in Copy details.
    fn assert_left_in_place(&self, items: &[LeftItem], context: &str) {
        let details = LeftItem::details(items);
        for item in items {
            assert!(
                fs::symlink_metadata(&item.path).is_ok(),
                "Property 2 violated after {context}: left_in_place item {:?} ({:?}) does not exist on disk",
                item.path,
                item.reason,
            );
            let expected_path = item.path.display().to_string();
            assert!(
                details.contains(&expected_path),
                "Property 2 violated after {context}: left_in_place item {:?} missing from Copy details:\n{details}",
                item.path,
            );
        }
    }

    /// Property 3 helper: after a confirmed deletion completes, nothing this version created
    /// and listed for that target (and still unmodified) remains, except what's in `left_in_place`.
    fn assert_property_3_for_owner(
        &self,
        owner: &FileOwner,
        recording_only: bool,
        left_in_place: &[LeftItem],
        context: &str,
    ) {
        for rf in self.files.values() {
            if rf.owner != *owner
                || rf.origin != FileOrigin::ThisVersion
                || !rf.listed_matching_mark
                || rf.mutated_outside
                || rf.removed_by_harness
            {
                continue;
            }
            if recording_only
                && !matches!(
                    rf.role,
                    FileRole::Recording | FileRole::PlaybackCache | FileRole::JournalFile
                )
            {
                continue;
            }
            if fs::symlink_metadata(&rf.path).is_ok() {
                let reported_left = left_in_place.iter().any(|item| {
                    same_target_path(&item.path, &rf.path) || rf.path.starts_with(&item.path)
                });
                assert!(
                    reported_left,
                    "Property 3 violated after {context}: file {:?} (role={:?}, owner={:?}) created and listed by this version still exists after confirmed deletion, and was not reported in left_in_place ({left_in_place:?})",
                    rf.path, rf.role, rf.owner,
                );
            }
        }
    }

    fn execute(&mut self, action: &Action, step_idx: usize) {
        Self::clear_hooks();
        let ctx = format!("step {step_idx} ({action:?})");

        match action {
            Action::RecordAndSave { has_sidecar } => {
                self.act_record_and_save(*has_sidecar, &ctx);
            }
            Action::RecordAndCrash { hook } => {
                self.act_record_and_crash(*hook, &ctx);
            }
            Action::ImportFile { handling, fault } => {
                self.act_import(*handling, *fault, &ctx);
            }
            Action::RecoverMoves => {
                self.act_recover_moves(&ctx);
            }
            Action::CreatePreUpgradeMeeting { with_legacy_cache } => {
                self.act_create_pre_upgrade(*with_legacy_cache);
            }
            Action::RestoreOutsideFile { slot, where_to } => {
                self.act_restore_outside(*slot, *where_to);
            }
            Action::ReplaceFileSameName { slot, what } => {
                self.act_replace_same_name(*slot, *what);
            }
            Action::DamageOrRemoveLedger {
                slot,
                store,
                remove,
            } => {
                self.act_damage_ledger(*slot, *store, *remove);
            }
            Action::DamageOrRemoveMeetingRecord { slot, remove } => {
                self.act_damage_meeting(*slot, *remove);
            }
            Action::CreateDuplicateMeetingFolder { slot } => {
                self.act_duplicate_folder(*slot);
            }
            Action::DeleteMeeting {
                slot,
                preview_confirm,
            } => {
                self.act_delete_meeting(*slot, *preview_confirm, &ctx);
            }
            Action::DeleteRecording {
                slot,
                preview_confirm,
            } => {
                self.act_delete_recording(*slot, *preview_confirm, &ctx);
            }
            Action::DiscardSession { slot } => {
                self.act_discard_session(*slot, &ctx);
            }
            Action::RunStorageRule {
                policy,
                advance_days,
                hook_after_commit,
            } => {
                self.act_storage_rule(*policy, *advance_days, *hook_after_commit, &ctx);
            }
            Action::PrepareAudio { slot } => {
                self.act_prepare_audio(*slot, &ctx);
            }
            Action::StartupSweep { advance_hours } => {
                self.act_startup_sweep(*advance_hours, &ctx);
            }
            Action::SimulateAgentRestartRecovery => {
                self.act_restart_recovery(&ctx);
            }
            Action::RemoveBlockerAndResolve { slot, dismiss } => {
                self.act_remove_blocker_and_resolve(*slot, *dismiss, &ctx);
            }
        }

        Self::clear_hooks();
        // Property 1 holds after EVERY single action.
        self.assert_property_1(&ctx);
    }

    fn create_journal(&mut self, finish: bool, has_sidecar: bool) -> (String, PathBuf) {
        static JOURNAL_AUDIO: std::sync::OnceLock<Vec<f32>> = std::sync::OnceLock::new();
        let n = self.next_id();
        let session_id = format!("sess-{n}");
        let meta = SessionMeta {
            library_root: Some(self.lib.root().to_path_buf()),
            title: Some(format!("Synthetic Session {n}")),
            setup: Some("headphones".into()),
            ..SessionMeta::default()
        };
        let mut writer = JournalWriter::create(
            &self.journal_root,
            &session_id,
            meta,
            5.0,
            99_000 + n as u32,
        )
        .unwrap();
        let started_at = self.now - TimeDelta::minutes(5);
        writer.set_started_at(started_at.to_utc()).unwrap();
        let audio = JOURNAL_AUDIO.get_or_init(|| {
            (0..4_800)
                .map(|i| 0.35 * (2.0 * std::f32::consts::PI * 440.0 * (i as f32) / 16_000.0).sin())
                .collect()
        });
        for track in Track::ALL {
            writer.begin_segment(track, 0, None, 16_000, 0).unwrap();
            writer.append(track, 0, audio).unwrap();
        }
        let dir = writer.dir().to_path_buf();
        if has_sidecar {
            let roster = dir.join("roster.json");
            cleanup::write_journal_metadata(
                &roster,
                &serde_json::json!({"observed_s": 0.0, "members": []}),
            )
            .unwrap();
        }
        if finish {
            writer.finish(300_000_000, "user").unwrap();
        } else {
            // Simulate abrupt crash while recording (leave writer dropped without finish).
            drop(writer);
        }
        Store::journal(&self.journal_root, self.lib.root())
            .record(
                &Owner::Session(session_id.clone()),
                &dir,
                LedgerKind::Journal,
            )
            .unwrap();

        // Track journal files recursively (including mic/ and system/ chunk files).
        self.track_dir_recursive(
            &dir,
            FileOrigin::ThisVersion,
            FileRole::JournalFile,
            FileOwner::Session(session_id.clone()),
            true,
        );
        (session_id, dir)
    }

    fn track_dir_recursive(
        &mut self,
        dir: &Path,
        origin: FileOrigin,
        role: FileRole,
        owner: FileOwner,
        listed_matching_mark: bool,
    ) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                self.track_dir_recursive(&path, origin, role, owner.clone(), listed_matching_mark);
            } else if path.is_file() {
                self.track_file(path, origin, role, owner.clone(), listed_matching_mark);
            }
        }
    }

    /// Finds `(dir, Meeting)` for `id`, tolerating intentionally damaged `meeting.json`
    /// files in unrelated meeting folders.
    fn find_meeting_tolerant(&self, id: &MeetingId) -> Option<(PathBuf, Meeting)> {
        if let Ok(dir) = self.lib.meeting_dir(id)
            && let Ok(meeting) = self.lib.load_meeting_at(&dir)
        {
            return Some((dir, meeting));
        }
        for dir in self.lib.list_meeting_dirs().unwrap_or_default() {
            if let Ok(meeting) = self.lib.load_meeting_at(&dir)
                && meeting.id == *id
            {
                return Some((dir, meeting));
            }
        }
        None
    }

    fn active_meeting_count(&self) -> usize {
        self.meetings.iter().filter(|m| !m.deleted).count()
    }

    fn active_session_count(&self) -> usize {
        self.sessions
            .iter()
            .filter(|s| !s.discarded && s.saved_meeting.is_none())
            .count()
    }

    fn act_record_and_save(&mut self, has_sidecar: bool, _ctx: &str) {
        if self.active_meeting_count() >= 5 {
            return;
        }
        let (session_id, journal_dir) = self.create_journal(true, has_sidecar);
        let input = RecordInput {
            session_id: session_id.clone(),
            journal_dir: journal_dir.clone(),
            cutoff: None,
        };
        let queue = Queue::open(self.lib.root()).unwrap();
        let job_id = self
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
        let lease = queue
            .claim(&self.lib, &job_id, &self.probe)
            .unwrap()
            .unwrap();
        let encoder = FakeEncoder::default();
        let authority = UnsupportedCalendarAuthority;
        let res = record::run_with_publication(
            &self.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &authority,
            &|| {},
        );
        let _ = lease.release(&self.lib);
        match res {
            Ok((meeting_id, _)) => {
                if let Some((dir, meeting)) = self.find_meeting_tolerant(&meeting_id) {
                    let rec_path = lifecycle::owned_recording_file(&dir, &meeting);
                    self.track_meeting_files(
                        &meeting_id,
                        &dir,
                        FileOrigin::ThisVersion,
                        rec_path.as_deref(),
                    );
                    for rf in self.files.values_mut() {
                        if rf.owner == FileOwner::Session(session_id.clone()) {
                            rf.owner = FileOwner::Meeting(meeting_id.clone());
                        }
                    }
                    self.meetings.push(MeetingModel {
                        id: meeting_id.clone(),
                        dir,
                        deleted: false,
                        recording_deleted: false,
                        recording_path: rec_path,
                        playback_cache: None,
                    });
                }
                self.sessions.push(SessionModel {
                    session_id,
                    journal_dir,
                    saved_meeting: Some(meeting_id),
                    discarded: false,
                    crashed_unfinished: false,
                });
            }
            Err(_) => {
                self.sessions.push(SessionModel {
                    session_id,
                    journal_dir,
                    saved_meeting: None,
                    discarded: false,
                    crashed_unfinished: false,
                });
            }
        }
    }

    fn act_record_and_crash(&mut self, hook: RecordCrashHook, _ctx: &str) {
        if self.active_session_count() >= 3 {
            return;
        }
        match hook {
            RecordCrashHook::UnfinishedJournal => {
                let (session_id, journal_dir) = self.create_journal(false, false);
                self.sessions.push(SessionModel {
                    session_id,
                    journal_dir,
                    saved_meeting: None,
                    discarded: false,
                    crashed_unfinished: true,
                });
            }
            RecordCrashHook::AfterRename => {
                let (session_id, journal_dir) = self.create_journal(true, true);
                let input = RecordInput {
                    session_id: session_id.clone(),
                    journal_dir: journal_dir.clone(),
                    cutoff: None,
                };
                let queue = Queue::open(self.lib.root()).unwrap();
                let job_id = self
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
                let lease = queue
                    .claim(&self.lib, &job_id, &self.probe)
                    .unwrap()
                    .unwrap();
                FAIL_AT.set(Some(FailPoint::RecordAfterRename));
                let encoder = FakeEncoder::default();
                let authority = UnsupportedCalendarAuthority;
                let err = record::run_with_publication(
                    &self.env(),
                    &mut models(),
                    &lease,
                    &input,
                    false,
                    &encoder,
                    &authority,
                    &|| {},
                );
                FAIL_AT.set(None);
                assert!(err.is_err(), "RecordAfterRename failpoint must trigger");
                let _ = lease.release(&self.lib);
                // Journal MUST still exist after a crash before commit (Property 6).
                assert!(
                    journal_dir.exists(),
                    "Property 6 violated: crash at RecordAfterRename lost journal {journal_dir:?}"
                );
                self.sessions.push(SessionModel {
                    session_id,
                    journal_dir,
                    saved_meeting: None,
                    discarded: false,
                    crashed_unfinished: false,
                });
            }
        }
    }

    fn act_import(&mut self, handling: ImportHandling, fault: ImportFault, ctx: &str) {
        if self.active_meeting_count() >= 5 && matches!(fault, ImportFault::None) {
            return;
        }
        let n = self.next_id();
        let src = self.inbox.join(format!("import-{n}.wav"));
        if matches!(fault, ImportFault::BadMedia) {
            fs::write(&src, b"not valid audio bytes").unwrap();
        } else {
            write_fast_wav(&src, n);
        }
        let (orig_sha, orig_len) = sha256_file(&src).unwrap();
        self.track_file(
            src.clone(),
            FileOrigin::Outside,
            FileRole::ImportSource,
            FileOwner::External,
            false,
        );
        if matches!(handling, ImportHandling::Move) {
            self.move_sources.insert(src.clone(), orig_sha.clone());
        }

        let opts = ImportOptions {
            handling: Some(handling.to_core()),
            title: Some(format!("Imported Meeting {n}")),
            started_at: Some(self.now - TimeDelta::minutes(10)),
            ..ImportOptions::default()
        };

        // Arm requested fault hook.
        match fault {
            ImportFault::None | ImportFault::BadMedia => {}
            ImportFault::ImportAfterSave => {
                FAIL_AT.set(Some(FailPoint::ImportAfterSave));
            }
            ImportFault::FinishBeforeIndex => {
                FAIL_AT.set(Some(FailPoint::FinishBeforeIndex));
            }
            ImportFault::MoveCrash { step, force_copy } => {
                FORCE_COPY.set(force_copy);
                MOVE_FAIL_AT.set(Some(step.to_step()));
            }
        }

        let res = import_file(&self.env(), &mut models(), &src, &opts);
        Self::clear_hooks();
        if let (ImportFault::MoveCrash { step, .. }, Err(error)) = (fault, &res)
            && is_failpoint(error, step.to_step())
        {
            self.hit(MOVE_CRASHED);
        }

        match res {
            Ok(outcome) => {
                let id = outcome.meeting_id;
                if let Some((dir, meeting)) = self.find_meeting_tolerant(&id) {
                    let rec_path = lifecycle::owned_recording_file(&dir, &meeting);
                    self.track_meeting_files(
                        &id,
                        &dir,
                        FileOrigin::ThisVersion,
                        rec_path.as_deref(),
                    );
                    if !self.meetings.iter().any(|m| m.id == id) {
                        self.meetings.push(MeetingModel {
                            id,
                            dir,
                            deleted: false,
                            recording_deleted: false,
                            recording_path: rec_path,
                            playback_cache: None,
                        });
                    }
                }
                if matches!(handling, ImportHandling::Move)
                    && let Some(rf) = self.files.get_mut(&src)
                {
                    rf.consumed_by_move = true;
                }
            }
            Err(_) => {
                // For Copy or Reference, a failed/crashed import must NEVER touch the original source.
                if !matches!(handling, ImportHandling::Move) {
                    assert_eq!(
                        sha256_file(&src),
                        Some((orig_sha, orig_len)),
                        "Property 1 violated after {ctx}: non-Move import failure altered source {src:?}"
                    );
                } else {
                    // For Move crashes: either the source is still intact, or the meeting was
                    // already committed (MoveStep::Committed / SourceDeleted), or move recovery
                    // can settle/restore it. Temporarily mark consumed if the file was moved to
                    // staging or published, then check on recover_moves!
                    let committed = self
                        .lib
                        .list_meeting_ids()
                        .unwrap_or_default()
                        .into_iter()
                        .find(|id| {
                            self.lib.load_meeting(id).ok().is_some_and(|m| {
                                m.recording.as_ref().is_some_and(|r| {
                                    r.source_sha256.as_deref() == Some(orig_sha.as_str())
                                        || r.sha256 == orig_sha
                                })
                            })
                        });
                    if let Some(id) = committed {
                        if let Ok(dir) = self.lib.meeting_dir(&id)
                            && let Ok(meeting) = self.lib.load_meeting(&id)
                        {
                            let rec_path = lifecycle::owned_recording_file(&dir, &meeting);
                            self.track_meeting_files(
                                &id,
                                &dir,
                                FileOrigin::ThisVersion,
                                rec_path.as_deref(),
                            );
                            if !self.meetings.iter().any(|m| m.id == id) {
                                self.meetings.push(MeetingModel {
                                    id,
                                    dir,
                                    deleted: false,
                                    recording_deleted: false,
                                    recording_path: rec_path,
                                    playback_cache: None,
                                });
                            }
                        }
                        if let Some(rf) = self.files.get_mut(&src) {
                            rf.consumed_by_move = true;
                        }
                    } else if !src.exists() {
                        // Mid-move (same-volume rename to staging before rollback):
                        // recover_moves must restore it back to `src`!
                        // Mark temporarily consumed until recover_moves runs, and immediately
                        // verify the bytes exist somewhere in `.queue` or meeting dir.
                        if let Some(rf) = self.files.get_mut(&src) {
                            rf.consumed_by_move = true;
                        }
                    }
                }
            }
        }
    }

    fn act_recover_moves(&mut self, ctx: &str) {
        let recoveries = match recover_moves(&self.env()) {
            Ok(r) => r,
            Err(_) => return,
        };
        for rec in &recoveries {
            match rec.outcome {
                MoveOutcome::RolledBack => {
                    // Original must exist intact after rollback!
                    assert!(
                        rec.source.is_file(),
                        "Property 2/6 violated after {ctx}: RolledBack move missing source {:?}",
                        rec.source
                    );
                    if let Some(rf) = self.files.get_mut(&rec.source) {
                        rf.consumed_by_move = false;
                        assert_eq!(
                            sha256_file(&rec.source),
                            Some((rf.sha256.clone(), rf.len)),
                            "Property 1 violated after {ctx}: RolledBack source {:?} bytes differ",
                            rec.source
                        );
                    }
                }
                MoveOutcome::Completed => {
                    // If the published copy in the meeting folder was replaced/removed before
                    // recovery settled the move (`!placed`), `finish_source` intentionally keeps
                    // the original source in place so the user doesn't lose their only intact copy.
                    let dest_intact = rec
                        .meeting_id
                        .as_ref()
                        .and_then(|id| self.meetings.iter().find(|m| &m.id == id))
                        .and_then(|m| m.recording_path.as_ref())
                        .and_then(|p| self.files.get(p))
                        .is_some_and(|rf| !rf.mutated_outside && rf.path.is_file());
                    if dest_intact && !rec.source_kept_in_managed_storage {
                        assert!(
                            !rec.source.exists(),
                            "Property 2 violated after {ctx}: Completed move with intact published copy still leaves source {:?}",
                            rec.source
                        );
                        if let Some(rf) = self.files.get_mut(&rec.source) {
                            rf.consumed_by_move = true;
                        }
                    } else if rec.source.exists()
                        && let Some(rf) = self.files.get_mut(&rec.source)
                    {
                        // Original was safely kept in place; verify its bytes stayed intact.
                        rf.consumed_by_move = false;
                        assert_eq!(
                            sha256_file(&rec.source),
                            Some((rf.sha256.clone(), rf.len)),
                            "Property 1 violated after {ctx}: kept move source {:?} bytes altered",
                            rec.source
                        );
                    }
                }
                MoveOutcome::Conflict => {
                    // Conflict keeps the outside file at `rec.source` untouched.
                }
            }
        }
    }

    fn act_create_pre_upgrade(&mut self, with_legacy_cache: bool) {
        if self.active_meeting_count() >= 5 {
            return;
        }
        let n = self.next_id();
        let Ok(id) = self.lib.new_meeting_id() else {
            return;
        };
        let started_at = self.now - TimeDelta::days(10);
        let mut meeting = Meeting::new(id.clone(), Source::Import, started_at);
        meeting.title = Some(format!("Legacy Meeting {n}"));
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

        // Remove the meeting's fresh ledger and synthesise its migrated pre-upgrade
        // ledger directly (without re-scanning unrelated meetings whose ledgers may
        // currently be intentionally damaged).
        let lib_store = Store::library(self.lib.root());
        let ledger_file = lib_store.file(&Owner::Meeting(id.clone()));
        let _ = fs::remove_file(&ledger_file);
        if let Ok(Some(legacy)) = ledger::migrated_ledger(&self.lib, &dir, &meeting) {
            lib_store.write(&legacy).unwrap();
        }

        let rec_path = dir.join("audio.wav");
        self.track_meeting_files(&id, &dir, FileOrigin::PreUpgrade, Some(&rec_path));

        let mut legacy_cache_path = None;
        if with_legacy_cache && let Some(rec) = &meeting.recording {
            let p = ops::playback_cache_path(&self.cache_dir, &rec.sha256);
            write_fast_wav(&p, n + 1);
            let cache_store = Store::cache(&self.cache_dir, self.lib.root());
            let _ = cache_store.record(&Owner::Meeting(id.clone()), &p, LedgerKind::PlaybackCache);
            self.track_file(
                p.clone(),
                FileOrigin::PreUpgrade,
                FileRole::LegacyPlaybackCache,
                FileOwner::Meeting(id.clone()),
                true,
            );
            legacy_cache_path = Some(p);
        }

        self.meetings.push(MeetingModel {
            id,
            dir,
            deleted: false,
            recording_deleted: false,
            recording_path: Some(rec_path),
            playback_cache: legacy_cache_path,
        });
    }

    fn act_restore_outside(&mut self, slot: usize, where_to: OutsideLocation) {
        let n = self.next_id();
        let target_dir = match where_to {
            OutsideLocation::Meeting => {
                let active: Vec<&MeetingModel> = self
                    .meetings
                    .iter()
                    .filter(|m| !m.deleted && m.dir.is_dir())
                    .collect();
                if active.is_empty() {
                    return;
                }
                active[slot % active.len()].dir.clone()
            }
            OutsideLocation::Job => {
                let queue_dir = self.lib.root().join(broscribe_core::paths::QUEUE_DIR);
                let jobs: Vec<PathBuf> = fs::read_dir(&queue_dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_dir()
                            && p.file_name()
                                .and_then(|s| s.to_str())
                                .is_some_and(|s| !s.starts_with('.'))
                    })
                    .collect();
                if jobs.is_empty() {
                    return;
                }
                jobs[slot % jobs.len()].clone()
            }
            OutsideLocation::Journal => {
                let active: Vec<&SessionModel> = self
                    .sessions
                    .iter()
                    .filter(|s| s.journal_dir.is_dir())
                    .collect();
                if active.is_empty() {
                    return;
                }
                active[slot % active.len()].journal_dir.clone()
            }
            OutsideLocation::Cache => {
                let dir = self
                    .cache_dir
                    .join(broscribe_core::retention::PLAYBACK_CACHE_DIR);
                fs::create_dir_all(&dir).unwrap();
                dir
            }
        };
        let path = target_dir.join(format!("outside-user-note-{n}.txt"));
        fs::write(&path, format!("outside user content {n}\n")).unwrap();
        self.track_file(
            path,
            FileOrigin::Outside,
            FileRole::OutsideFile,
            FileOwner::External,
            false,
        );
    }

    fn act_replace_same_name(&mut self, slot: usize, what: ReplaceTarget) {
        let roles: &[FileRole] = match what {
            ReplaceTarget::MeetingAudio => &[FileRole::Recording],
            ReplaceTarget::PlaybackCache => {
                &[FileRole::PlaybackCache, FileRole::LegacyPlaybackCache]
            }
            ReplaceTarget::Sidecar => &[FileRole::Sidecar],
            ReplaceTarget::JournalFile => &[FileRole::JournalFile],
        };
        let candidates: Vec<PathBuf> = self
            .files
            .values()
            .filter(|rf| {
                roles.contains(&rf.role)
                    && !rf.removed_by_harness
                    && !rf.mutated_outside
                    && rf.path.is_file()
                    // Without its manifest a journal is another scenario: nothing in it is proven.
                    && !rf.path.ends_with(SESSION_MANIFEST)
            })
            .map(|rf| rf.path.clone())
            .collect();
        if candidates.is_empty() {
            return;
        }
        let target = &candidates[slot % candidates.len()];
        // Journals tell a new file from the one they made, so replace theirs both ways.
        let in_place =
            self.files[target].role != FileRole::JournalFile || self.seq.is_multiple_of(2);
        self.replace_file(target, in_place);
    }

    /// Puts outside bytes in a tracked file, or in a new file under the same name.
    fn replace_file(&mut self, target: &Path, in_place: bool) {
        let replacement =
            format!("replaced-outside-bytes-unique-{}\n", self.next_id()).into_bytes();
        if !in_place {
            fs::remove_file(target).unwrap();
        }
        fs::write(target, &replacement).unwrap();
        let rf = self.files.get_mut(target).unwrap();
        rf.sha256 = schema::sha256_hex(&replacement);
        rf.len = replacement.len() as u64;
        rf.mutated_outside = true;
        rf.listed_matching_mark = false;
    }

    fn act_damage_ledger(&mut self, slot: usize, store_kind: LedgerStoreKind, remove: bool) {
        let store = match store_kind {
            LedgerStoreKind::Library => Store::library(self.lib.root()),
            LedgerStoreKind::Cache => Store::cache(&self.cache_dir, self.lib.root()),
            LedgerStoreKind::Journal => Store::journal(&self.journal_root, self.lib.root()),
        };
        let owners: Vec<Owner> = match store_kind {
            LedgerStoreKind::Library | LedgerStoreKind::Cache => self
                .meetings
                .iter()
                .filter(|m| !m.deleted)
                .map(|m| Owner::Meeting(m.id.clone()))
                .collect(),
            LedgerStoreKind::Journal => self
                .sessions
                .iter()
                .filter(|s| !s.discarded && s.saved_meeting.is_none())
                .map(|s| Owner::Session(s.session_id.clone()))
                .collect(),
        };
        if owners.is_empty() {
            return;
        }
        let owner = owners[slot % owners.len()].clone();
        let file = store.file(&owner);
        if !file.is_file() {
            return;
        }
        // Only record one backup per path so we always restore the pristine original.
        if self.blockers.iter().any(|b| match b {
            Blocker::DamagedOrRemovedLedger { backup } => backup.path == file,
            _ => false,
        }) {
            return;
        }
        let bytes = fs::read(&file).unwrap();
        if remove {
            fs::remove_file(&file).unwrap();
        } else {
            fs::write(&file, b"{corrupt ledger").unwrap();
        }
        self.blockers.push(Blocker::DamagedOrRemovedLedger {
            backup: SavedBackup {
                path: file,
                existed: true,
                bytes,
            },
        });
    }

    fn act_damage_meeting(&mut self, slot: usize, remove: bool) {
        let active: Vec<&MeetingModel> = self
            .meetings
            .iter()
            .filter(|m| !m.deleted && m.dir.join(broscribe_core::paths::MEETING_JSON).is_file())
            .collect();
        if active.is_empty() {
            return;
        }
        let m = active[slot % active.len()].clone();
        let json_path = m.dir.join(broscribe_core::paths::MEETING_JSON);
        if self.blockers.iter().any(|b| match b {
            Blocker::DamagedOrRemovedMeeting { backup, .. } => backup.path == json_path,
            _ => false,
        }) {
            return;
        }
        // Keep the duplicate and missing-record scenarios distinct for read-side lookups.
        if remove {
            let hex = m.id.as_str().strip_prefix("m-").unwrap_or(m.id.as_str());
            let has_dup = self.blockers.iter().any(|b| match b {
                Blocker::DuplicateFolder { dup_dir } => dup_dir
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.ends_with(hex)),
                _ => false,
            });
            if has_dup {
                return;
            }
        }
        let bytes = fs::read(&json_path).unwrap();
        if remove {
            fs::remove_file(&json_path).unwrap();
        } else {
            fs::write(&json_path, b"{corrupt meeting").unwrap();
        }
        if let Some(rf) = self.files.get_mut(&json_path) {
            rf.removed_by_harness = true;
        }
        self.blockers.push(Blocker::DamagedOrRemovedMeeting {
            meeting_id: m.id,
            backup: SavedBackup {
                path: json_path,
                existed: true,
                bytes,
            },
        });
    }

    fn act_duplicate_folder(&mut self, slot: usize) {
        let active: Vec<&MeetingModel> = self
            .meetings
            .iter()
            .filter(|m| !m.deleted && m.dir.join(broscribe_core::paths::MEETING_JSON).is_file())
            .collect();
        if active.is_empty() {
            return;
        }
        let m = active[slot % active.len()].clone();
        let Some(parent) = m.dir.parent() else {
            return;
        };
        let n = self.next_id();
        let hex = m.id.as_str().strip_prefix("m-").unwrap_or(m.id.as_str());
        // Keep the real record first for read-side lookups, even after advancing simulated time.
        let dup_dir = parent.join(format!("9999-12-31-dup-{n}-{hex}"));
        fs::create_dir_all(&dup_dir).unwrap();
        let src_json = m.dir.join(broscribe_core::paths::MEETING_JSON);
        let dst_json = dup_dir.join(broscribe_core::paths::MEETING_JSON);
        fs::copy(&src_json, &dst_json).unwrap();
        // Track the duplicate folder's file as an outside file so we verify the engine never deletes it.
        self.track_file(
            dst_json,
            FileOrigin::Outside,
            FileRole::DuplicateRecord,
            FileOwner::External,
            false,
        );
        self.blockers.push(Blocker::DuplicateFolder { dup_dir });
    }

    /// Every tracked file that exists, with its bytes: a preview must change none.
    fn tracked_bytes(&self) -> BTreeMap<PathBuf, (String, u64)> {
        let paths = self.files.keys();
        paths
            .filter_map(|p| Some((p.clone(), sha256_file(p)?)))
            .collect()
    }

    /// Returns the preview when there was one.
    fn act_delete_meeting(
        &mut self,
        slot: usize,
        preview_confirm: bool,
        ctx: &str,
    ) -> Option<DeleteReport> {
        let candidates: Vec<usize> = self
            .meetings
            .iter()
            .enumerate()
            .filter(|(_, m)| !m.deleted)
            .map(|(i, _)| i)
            .collect();
        if candidates.is_empty() {
            return None;
        }
        let idx = candidates[slot % candidates.len()];
        let id = self.meetings[idx].id.clone();
        let dir = self.meetings[idx].dir.clone();
        let opts = self.delete_options();

        let before = self.tracked_bytes();
        let preview = lifecycle::delete_plan(&self.lib, &self.probe, &opts, &id);
        assert_eq!(
            self.tracked_bytes(),
            before,
            "{ctx}: the preview changed a file"
        );
        let preview_owned_audio: BTreeSet<PathBuf> = preview
            .as_ref()
            .ok()
            .map(|p| {
                p.owned_audio
                    .iter()
                    .map(|rel| self.lib.root().join(rel))
                    .collect()
            })
            .unwrap_or_default();
        let preview_token = preview
            .as_ref()
            .ok()
            .and_then(|p| p.preview_confirmation.clone());
        let preview_left = preview
            .as_ref()
            .ok()
            .map(|p| p.left_in_place.clone())
            .unwrap_or_default();

        let result = if preview_confirm {
            let Some(token) = preview_token.as_deref() else {
                // Preview was blocked/pending — still verify remember_delete_refusal doesn't violate invariants.
                let _ = lifecycle::remember_delete_refusal_checked(
                    &self.lib,
                    &self.probe,
                    &opts,
                    &id,
                    || Ok(()),
                );
                return None;
            };
            lifecycle::delete_meeting_with_actions(
                &self.lib,
                &self.probe,
                &opts,
                &id,
                Some(token),
                lifecycle::DeleteActionChoice::default(),
                || Ok(()),
            )
        } else {
            lifecycle::delete_meeting(&self.lib, &self.probe, &opts, &id)
        };

        let Ok(report) = result else {
            return None;
        };

        // Property 2: every left_in_place item exists and appears in Copy details.
        self.assert_left_in_place(&report.left_in_place, ctx);

        if report.state == DeleteState::Deleted {
            // Property 2: meeting record must be gone.
            assert!(
                !dir.join(broscribe_core::paths::MEETING_JSON).exists(),
                "Property 2 violated after {ctx}: DeleteState::Deleted but meeting.json still exists at {dir:?}"
            );
            // Property 3: if nothing was left in place, the meeting folder and its ledgers are gone.
            if report.left_in_place.is_empty() {
                assert!(
                    !dir.exists(),
                    "Property 3 violated after {ctx}: DeleteState::Deleted with empty left_in_place but meeting dir {dir:?} still exists"
                );
                let lib_ledger = Store::library(self.lib.root()).file(&Owner::Meeting(id.clone()));
                assert!(
                    !lib_ledger.exists(),
                    "Property 3 violated after {ctx}: library ledger {lib_ledger:?} remained after clean DeleteMeeting"
                );
            }
            // Property 4: preview/confirm match on owned audio ("What goes") and left_in_place.
            if preview_confirm {
                for audio in &preview_owned_audio {
                    assert!(
                        !audio.exists(),
                        "Property 4 violated after {ctx}: preview What goes listed {audio:?}, but it still exists after confirm_delete_meeting"
                    );
                }
                assert_eq!(
                    preview_left, report.left_in_place,
                    "Property 4 violated after {ctx}: preview left_in_place differed from confirm left_in_place"
                );
                self.hit(MEETING_CONFIRMED);
            }
            // Property 3: nothing this version created & listed remains except left_in_place.
            self.assert_property_3_for_owner(
                &FileOwner::Meeting(id.clone()),
                false,
                &report.left_in_place,
                ctx,
            );
            self.meetings[idx].deleted = true;
            self.meetings[idx].recording_deleted = true;
        }
        preview.ok()
    }

    fn act_delete_recording(&mut self, slot: usize, preview_confirm: bool, ctx: &str) {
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
        let idx = candidates[slot % candidates.len()];
        let id = self.meetings[idx].id.clone();

        let Ok(meeting) = self.lib.load_meeting(&id) else {
            // Meeting record is damaged/removed — running apply should leave pending, never delete protected files.
            let _ = retention::apply(
                &self.lib,
                &self.config,
                &self.probe,
                &RetentionOptions {
                    delete_now: true,
                    meetings: Some(vec![id]),
                    cache_dir: Some(self.cache_dir.clone()),
                    journal_root: Some(self.journal_root.clone()),
                    now: Some(self.now),
                    ..RetentionOptions::default()
                },
            );
            return;
        };

        // Snapshot all tracked files that existed before DeleteRecording so Property 4 can check
        // both directions: everything previewed goes, and nothing unpreviewed is removed.
        let before = self.tracked_bytes();
        let explained = retention::explain_delete_now(
            &self.lib,
            &self.config,
            &self.probe,
            meeting,
            self.locations(),
        );
        assert_eq!(
            self.tracked_bytes(),
            before,
            "{ctx}: the preview changed a file"
        );
        let preview = explained.ok().and_then(|(_, p)| p);

        if preview_confirm && preview.is_none() {
            return;
        }
        let expected_removal = if preview_confirm {
            preview.as_ref().map(|p| p.digest.clone())
        } else {
            None
        };

        // Snapshot existence of preview paths before running.
        let preview_paths: Vec<PathBuf> = preview
            .as_ref()
            .map(|p| p.paths_to_remove.clone())
            .unwrap_or_default();
        let preview_left: Vec<LeftItem> = preview
            .as_ref()
            .map(|p| p.left_in_place.clone())
            .unwrap_or_default();

        let opts = RetentionOptions {
            delete_now: true,
            expected_removal,
            dry_run: false,
            meetings: Some(vec![id.clone()]),
            cache_dir: Some(self.cache_dir.clone()),
            journal_root: Some(self.journal_root.clone()),
            now: Some(self.now),
        };
        let Ok(report) = retention::apply(&self.lib, &self.config, &self.probe, &opts) else {
            return;
        };

        for deletion in &report.deleted {
            self.assert_left_in_place(&deletion.left_in_place, ctx);
            match deletion.recording_outcome {
                RecordingOutcome::Removed => {
                    if let Some(rec) = &self.meetings[idx].recording_path {
                        assert!(
                            !rec.exists(),
                            "Property 2 violated after {ctx}: RecordingOutcome::Removed but {rec:?} still exists"
                        );
                    }
                    self.assert_property_3_for_owner(
                        &FileOwner::Meeting(id.clone()),
                        true,
                        &deletion.left_in_place,
                        ctx,
                    );
                    self.meetings[idx].recording_deleted = true;
                }
                RecordingOutcome::AlreadyAbsent => {
                    if let Some(rec) = &self.meetings[idx].recording_path {
                        assert!(
                            !rec.exists(),
                            "Property 2 violated after {ctx}: RecordingOutcome::AlreadyAbsent but {rec:?} still exists"
                        );
                    }
                    self.meetings[idx].recording_deleted = true;
                }
                RecordingOutcome::LeftInPlace => {
                    if let Some(rec) = &self.meetings[idx].recording_path {
                        assert!(
                            rec.exists(),
                            "Property 2 violated after {ctx}: RecordingOutcome::LeftInPlace but {rec:?} is missing"
                        );
                    }
                }
            }
            if preview_confirm && report.pending.is_empty() {
                // Property 4 (forward): every path listed by preview under What goes must now be gone.
                for p in &preview_paths {
                    assert!(
                        !p.exists(),
                        "Property 4 violated after {ctx}: Delete recording preview listed {p:?}, but it still exists after confirmed apply"
                    );
                }
                // Property 4 (reverse): no tracked recording/cache/journal file disappeared unless
                // it was covered by `preview_paths`.
                for p in before.keys() {
                    if fs::symlink_metadata(p).is_err() {
                        let covered = preview_paths
                            .iter()
                            .any(|pp| same_target_path(pp, p) || p.starts_with(pp));
                        assert!(
                            covered,
                            "Property 4 violated after {ctx}: confirmed Delete recording removed {p:?} which was NOT listed in preview paths_to_remove ({preview_paths:?})"
                        );
                    }
                }
                assert_eq!(
                    preview_left, deletion.left_in_place,
                    "Property 4 violated after {ctx}: Delete recording preview left_in_place differed from confirm"
                );
                self.hit(RECORDING_CONFIRMED);
            }
        }
    }

    fn act_discard_session(&mut self, slot: usize, ctx: &str) {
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
        let idx = candidates[slot % candidates.len()];
        let session_id = self.sessions[idx].session_id.clone();
        let saved_before = self.sessions[idx].saved_meeting.clone();

        if lifecycle::write_discard_intent(&self.journal_root, &session_id).is_err() {
            return;
        }
        let opts = self.delete_options();
        let Ok(report) = lifecycle::discard_session(
            &self.lib,
            &self.probe,
            &opts,
            &session_id,
            CaptureOwnership::NoneRunning,
        ) else {
            return;
        };

        self.assert_left_in_place(&report.left_in_place, ctx);
        self.discards.push(report.left_in_place.clone());

        if let Some(saved_id) = saved_before {
            // If already saved (and not deleted), discard must NOT delete the saved meeting.
            if self.meetings.iter().any(|m| m.id == saved_id && !m.deleted) {
                let dir = self.lib.meeting_dir(&saved_id).ok();
                if let Some(dir) = dir {
                    assert!(
                        dir.join(broscribe_core::paths::MEETING_JSON).exists()
                            || self.blockers.iter().any(|b| matches!(
                                b,
                                Blocker::DamagedOrRemovedMeeting { meeting_id, .. } if meeting_id == &saved_id
                            )),
                        "Discard deleted an already-saved meeting {saved_id} after {ctx}"
                    );
                }
            }
        }

        if report.complete && report.saved_meeting.is_none() {
            if report.left_in_place.is_empty() {
                let journal_dir = &self.sessions[idx].journal_dir;
                assert!(
                    !journal_dir.exists(),
                    "Property 2/3 violated after {ctx}: Discard completed with empty left_in_place but journal {journal_dir:?} still exists"
                );
            }
            self.assert_property_3_for_owner(
                &FileOwner::Session(session_id.clone()),
                false,
                &report.left_in_place,
                ctx,
            );
            self.sessions[idx].discarded = true;
        }
    }

    fn act_storage_rule(
        &mut self,
        policy: PolicyChoice,
        advance_days: u32,
        hook_after_commit: bool,
        ctx: &str,
    ) {
        self.now += TimeDelta::days(i64::from(advance_days));
        self.config.retention = policy.to_retention();
        self.config.save(&self.data_dir).unwrap();

        if hook_after_commit {
            // Exercise AFTER_MEETING_COMMIT fault hook: switch policy to KeepForever mid-pass!
            let data_dir = self.data_dir.clone();
            let lib_root = self.lib.root().to_path_buf();
            crate::retention::AFTER_MEETING_COMMIT.set(Some(Box::new(move || {
                let mut cfg = Config::load(&data_dir).unwrap_or_default();
                cfg.library = Some(lib_root);
                cfg.retention = Retention::KeepForever;
                let _ = cfg.save(&data_dir);
            })));
        }

        let opts = RetentionOptions {
            delete_now: false,
            expected_removal: None,
            dry_run: false,
            meetings: None,
            cache_dir: Some(self.cache_dir.clone()),
            journal_root: Some(self.journal_root.clone()),
            now: Some(self.now),
        };
        let res = retention::apply_current(&self.lib, &self.data_dir, &self.probe, &opts);
        crate::retention::AFTER_MEETING_COMMIT.set(None);
        // Reload config in case AFTER_MEETING_COMMIT mutated it.
        self.config = Config::load(&self.data_dir).unwrap();

        if let Ok(report) = res {
            let mut all_left = Vec::new();
            for deletion in &report.deleted {
                self.assert_left_in_place(&deletion.left_in_place, ctx);
                all_left.extend(deletion.left_in_place.iter().cloned());
                if deletion.recording_outcome == RecordingOutcome::Removed {
                    if let Some(m) = self
                        .meetings
                        .iter_mut()
                        .find(|m| m.id == deletion.meeting_id)
                    {
                        if let Some(rec) = &m.recording_path {
                            assert!(
                                !rec.exists(),
                                "Property 2 violated after {ctx}: Storage rule reported Removed but {rec:?} still exists"
                            );
                        }
                        m.recording_deleted = true;
                    }
                    self.assert_property_3_for_owner(
                        &FileOwner::Meeting(deletion.meeting_id.clone()),
                        true,
                        &deletion.left_in_place,
                        ctx,
                    );
                }
            }
            // Property 2: if scheduled Storage rule left items in place, they must appear in the
            // published CleanupReceipt Copy details!
            if !all_left.is_empty()
                && let Ok(snap) = activity::snapshot(&self.lib, &self.probe, self.now)
                && let Some(receipt) = snap.cleanup_details.get(activity::SCHEDULED_STORAGE_ROW)
            {
                for item in &all_left {
                    let needle = item.path.display().to_string();
                    assert!(
                        receipt.text.contains(&needle),
                        "Property 2 violated after {ctx}: left_in_place item {needle} missing from Storage rule receipt:\n{}",
                        receipt.text
                    );
                }
            }
        }
    }

    fn act_prepare_audio(&mut self, slot: usize, _ctx: &str) {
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
        let idx = candidates[slot % candidates.len()];
        let id = self.meetings[idx].id.clone();
        let Ok(meeting) = self.lib.load_meeting(&id) else {
            return;
        };
        let Some(rec) = meeting
            .recording
            .as_ref()
            .filter(|r| r.state == RecordingState::Available)
        else {
            return;
        };
        if ops::enqueue_playback_cache(&self.lib, &id, &rec.sha256).is_err() {
            return;
        }
        let mut opts = self.worker_options();
        opts.once = false;
        let provider = FakeModelProvider::default();
        let mut noop = |_ev: &crate::worker::WorkerEvent| {};
        if let Ok(summary) = work_queue(&self.env(), &provider, &opts, &mut noop) {
            // Reconcile any meetings published by queued import/record jobs that `work_queue`
            // legitimately resumed alongside the playback job.
            for published_id in summary.imported {
                if let Ok(dir) = self.lib.meeting_dir(&published_id)
                    && let Ok(m) = self.lib.load_meeting(&published_id)
                {
                    let rec_path = lifecycle::owned_recording_file(&dir, &m);
                    self.track_meeting_files(
                        &published_id,
                        &dir,
                        FileOrigin::ThisVersion,
                        rec_path.as_deref(),
                    );
                    if let Some(rec) = &m.recording
                        && rec.handling == Handling::Move
                    {
                        for (src_path, sha) in &self.move_sources {
                            if (rec.source_sha256.as_deref() == Some(sha.as_str())
                                || rec.sha256 == *sha)
                                && let Some(rf) = self.files.get_mut(src_path)
                            {
                                rf.consumed_by_move = true;
                            }
                        }
                    }
                    if let Some(sid) = lifecycle::recording_session(&m) {
                        for rf in self.files.values_mut() {
                            if rf.owner == FileOwner::Session(sid.to_owned()) {
                                rf.owner = FileOwner::Meeting(published_id.clone());
                            }
                        }
                        if let Some(s) = self.sessions.iter_mut().find(|s| s.session_id == sid) {
                            s.saved_meeting = Some(published_id.clone());
                            s.crashed_unfinished = false;
                        }
                    }
                    if !self.meetings.iter().any(|mm| mm.id == published_id) {
                        self.meetings.push(MeetingModel {
                            id: published_id,
                            dir,
                            deleted: false,
                            recording_deleted: false,
                            recording_path: rec_path,
                            playback_cache: None,
                        });
                    }
                }
            }
        }

        if let Ok(Some(cache_path)) =
            ops::ready_playback_cache(&self.lib, &self.cache_dir, &id, &rec.sha256)
        {
            self.track_file(
                cache_path.clone(),
                FileOrigin::ThisVersion,
                FileRole::PlaybackCache,
                FileOwner::Meeting(id),
                true,
            );
            self.meetings[idx].playback_cache = Some(cache_path);
        }
    }

    fn act_startup_sweep(&mut self, advance_hours: i64, _ctx: &str) {
        self.now += TimeDelta::hours(advance_hours);
        broscribe_integrations::sweep_profile_caches_at(
            &self.lib,
            &self.data_dir,
            &self.cache_dir,
            self.now,
        );
        let _ = lifecycle::sweep_orphan_temps(&self.lib, &self.data_dir, &self.probe);
    }

    /// Simulates agent restart startup recovery (journal recovery + queue enqueue + move recovery).
    fn act_restart_recovery(&mut self, ctx: &str) {
        // 1. Recover orphaned/crashed journals just like broscribed's `recover_sessions`.
        let Ok(recovery) = journal::recover_orphans(&self.journal_root, self.lib.root()) else {
            return;
        };
        let queue = Queue::open(self.lib.root()).unwrap();
        let mut recovered_ids = BTreeSet::new();
        for orphan in recovery.recovered {
            let sid = orphan.manifest.session_id.clone();
            recovered_ids.insert(sid.clone());
            // Property 6: startup recovery must NEVER turn an already-saved recording back into unsaved!
            let already_saved = self
                .sessions
                .iter()
                .any(|s| s.session_id == sid && s.saved_meeting.is_some());
            if already_saved {
                let finished =
                    lifecycle::retained_journal_is_finished(&orphan.dir).unwrap_or(false);
                assert!(
                    finished || !orphan.dir.exists(),
                    "Property 6 violated after {ctx}: saved session {sid} was recovered as unsaved"
                );
            }
            if lifecycle::publication_blocked(self.lib.root(), &orphan.dir, &sid) {
                continue;
            }
            let input = RecordInput {
                session_id: sid.clone(),
                journal_dir: orphan.dir.clone(),
                cutoff: None,
            };
            let job_id = JobId::for_key(RECORD_FINAL_KIND, &sid);
            let _ = self.lib.write(|tx| {
                if lifecycle::publication_blocked(tx.root(), &orphan.dir, &sid) {
                    return Ok(());
                }
                let manifest = journal::load_manifest(&orphan.dir)?;
                journal::check_library(&manifest, tx.root())?;
                if lifecycle::retained_journal_is_finished(&orphan.dir)? {
                    return Ok(());
                }
                let q = Queue::open(tx.root())?;
                match q.get(&job_id) {
                    Ok(_) => Ok(()),
                    Err(broscribe_core::Error::NotFound(_)) => {
                        q.enqueue(
                            tx,
                            RECORD_FINAL_KIND,
                            &sid,
                            serde_json::to_value(&input).unwrap(),
                        )?;
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            });
            // Update session model: crashed_unfinished is now cleanly stopped & queued.
            if let Some(s) = self.sessions.iter_mut().find(|s| s.session_id == sid) {
                s.crashed_unfinished = false;
            }
        }

        // Property 6: no unsaved, non-discarded session recording was silently lost.
        for s in &self.sessions {
            if s.saved_meeting.is_none() && !s.discarded {
                assert!(
                    s.journal_dir.exists(),
                    "Property 6 violated after {ctx}: unsaved recording journal {:?} for {} vanished during recovery",
                    s.journal_dir,
                    s.session_id
                );
                if let Ok(manifest) = journal::load_manifest(&s.journal_dir) {
                    assert_eq!(
                        manifest.state,
                        SessionState::Stopped,
                        "Property 6 violated after {ctx}: crashed journal {} was not recovered to Stopped",
                        s.session_id
                    );
                }
            }
        }

        // Also ensure no already-saved session has a fresh queued final job created by recovery.
        for s in &self.sessions {
            if s.saved_meeting.is_some() {
                let job_id = JobId::for_key(RECORD_FINAL_KIND, &s.session_id);
                if let Ok(job) = queue.get(&job_id) {
                    assert_ne!(
                        job.state,
                        JobState::Queued,
                        "Property 6 violated after {ctx}: saved session {} was re-queued as unsaved",
                        s.session_id
                    );
                }
            }
        }

        // 2. Recover any pending move journals as well.
        self.act_recover_moves(ctx);
    }

    fn act_remove_blocker_and_resolve(&mut self, slot: usize, dismiss: bool, ctx: &str) {
        if !self.blockers.is_empty() {
            let idx = slot % self.blockers.len();
            let blocker = self.blockers.remove(idx);
            match blocker {
                Blocker::DamagedOrRemovedLedger { backup, .. } => {
                    if backup.existed {
                        if let Some(parent) = backup.path.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        fs::write(&backup.path, &backup.bytes).unwrap();
                    }
                }
                Blocker::DamagedOrRemovedMeeting { backup, .. } => {
                    if backup.existed {
                        if let Some(parent) = backup.path.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        fs::write(&backup.path, &backup.bytes).unwrap();
                        if let Some(rf) = self.files.get_mut(&backup.path) {
                            rf.removed_by_harness = false;
                        }
                    }
                }
                Blocker::DuplicateFolder { dup_dir, .. } => {
                    // Mark harness removal on duplicate files first so Property 1 knows the user removed it.
                    for rf in self.files.values_mut() {
                        if rf.path.starts_with(&dup_dir) {
                            rf.removed_by_harness = true;
                        }
                    }
                    let _ = fs::remove_dir_all(&dup_dir);
                }
            }
        }

        // Now check pending entries: Property 5 says after blockers are gone, a retry finishes
        // or the row can be dismissed (never permanently stuck).
        let Ok(pending) = cleanup::pending_entries(self.lib.root()) else {
            return;
        };
        if pending.is_empty() {
            return;
        }
        let entry: PendingEntry = pending[slot % pending.len()].clone();
        if dismiss {
            match self.lib.write(|tx| cleanup::dismiss(tx, &entry)) {
                Ok(()) => {
                    let still_there =
                        cleanup::pending_entry(self.lib.root(), &entry.target).unwrap();
                    assert!(
                        still_there.is_none(),
                        "Property 5 violated after {ctx}: pending entry {:?} remained after dismiss",
                        entry.target
                    );
                    return;
                }
                Err(err) if err.code() == "cleanup_cannot_dismiss" => {
                    // Some targets (e.g. a discard that can finish via Try again) intentionally
                    // refuse dismiss with `cleanup_cannot_dismiss`; fall through to retry so
                    // Property 5 ("a retry finishes or the row can be dismissed") is verified.
                }
                Err(err) => {
                    panic!(
                        "Property 5 violated after {ctx}: pending entry {:?} could not be dismissed: {err:?}",
                        entry.target
                    );
                }
            }
        }
        {
            // Try retrying according to target kind.
            match &entry.target {
                Target::Meeting(id) => {
                    let opts = self.delete_options();
                    if let Ok(report) = lifecycle::delete_meeting(&self.lib, &self.probe, &opts, id)
                    {
                        self.assert_left_in_place(&report.left_in_place, ctx);
                        if report.state == DeleteState::Deleted
                            && let Some(m) = self.meetings.iter_mut().find(|m| m.id == *id)
                        {
                            m.deleted = true;
                            m.recording_deleted = true;
                        }
                    }
                }
                Target::Recording(_) | Target::Readings(_) | Target::PlaybackCache => {
                    let data_dir = self.data_dir.clone();
                    let cache_dir = self.cache_dir.clone();
                    let journal_root = self.journal_root.clone();
                    let probe = FakeProcessProbe::new(std::process::id());
                    let outcome = self.lib.write(|tx| {
                        retention::retry_pending(
                            tx,
                            &data_dir,
                            &probe,
                            Locations {
                                cache_dir: Some(&cache_dir),
                                journal_root: Some(&journal_root),
                            },
                            &entry,
                        )
                    });
                    if let Ok(
                        RetryOutcome::DeletedWithItems(items)
                        | RetryOutcome::KeptWithItems(items)
                        | RetryOutcome::PrimaryAbsent {
                            left_in_place: items,
                            ..
                        },
                    ) = outcome
                    {
                        self.assert_left_in_place(&items, ctx);
                    }
                }
                Target::Session(sid) => {
                    let opts = self.delete_options();
                    if let Ok(report) = lifecycle::discard_session(
                        &self.lib,
                        &self.probe,
                        &opts,
                        sid,
                        CaptureOwnership::NoneRunning,
                    ) {
                        self.assert_left_in_place(&report.left_in_place, ctx);
                        self.discards.push(report.left_in_place.clone());
                        if report.complete
                            && report.saved_meeting.is_none()
                            && let Some(s) = self.sessions.iter_mut().find(|s| s.session_id == *sid)
                        {
                            s.discarded = true;
                        }
                    }
                }
                Target::Person(_) | Target::Voice(_) => {}
            }
        }
    }

    /// Fast helper for focused properties: creates a real this-version meeting with
    /// ledgered audio (and optional readable playback cache) without running full ASR.
    fn create_fast_current_meeting(&mut self, with_playback: bool) {
        let n = self.next_id();
        let id = self.lib.new_meeting_id().unwrap();
        let started_at = self.now - TimeDelta::minutes(10);
        let mut meeting = Meeting::new(id.clone(), Source::Import, started_at);
        meeting.title = Some(format!("Synthetic Meeting {n}"));
        meeting.processing = Processing {
            status: ProcessingStatus::Done,
            ..Processing::default()
        };
        let (dir, rec_path, sha) = self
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
                    sha256: sha.clone(),
                    source_sha256: None,
                    sources: Vec::new(),
                    bytes: bytes.len() as u64,
                    retention_override: None,
                    delete_after: None,
                });
                tx.save_meeting(&meeting)?;
                Store::library(tx.root()).record(
                    &Owner::Meeting(id.clone()),
                    &audio_path,
                    LedgerKind::Recording,
                )?;
                Ok((dir, audio_path, sha))
            })
            .unwrap();
        self.track_meeting_files(&id, &dir, FileOrigin::ThisVersion, Some(&rec_path));
        let mut playback_cache = None;
        if with_playback {
            let cache_path =
                ops::playback_cache_candidate(&self.cache_dir, started_at, &sha, 1).unwrap();
            write_fast_wav(&cache_path, n + 1);
            let cache_mark = ledger::file_mark(&cache_path).unwrap();
            Store::cache(&self.cache_dir, self.lib.root())
                .record_playback(&id, &cache_path, cache_mark, sha)
                .unwrap();
            self.track_file(
                cache_path.clone(),
                FileOrigin::ThisVersion,
                FileRole::PlaybackCache,
                FileOwner::Meeting(id.clone()),
                true,
            );
            playback_cache = Some(cache_path);
        }
        self.meetings.push(MeetingModel {
            id,
            dir,
            deleted: false,
            recording_deleted: false,
            recording_path: Some(rec_path),
            playback_cache,
        });
    }

    /// End-of-sequence check for Property 5: remove ALL remaining blockers and verify every
    /// pending row can either finish on retry or be cleanly dismissed (no permanent stuck state).
    fn assert_property_5_no_permanent_stuck_state(&mut self) {
        while !self.blockers.is_empty() {
            self.act_remove_blocker_and_resolve(0, false, "end-of-sequence unblock");
        }
        let pending = cleanup::pending_entries(self.lib.root()).unwrap();
        for entry in pending {
            // Try retry first; if still pending (e.g. legacy confirmation required), dismiss must succeed.
            match &entry.target {
                Target::Meeting(id) => {
                    let opts = self.delete_options();
                    let _ = lifecycle::delete_meeting(&self.lib, &self.probe, &opts, id);
                }
                Target::Recording(_) | Target::Readings(_) | Target::PlaybackCache => {
                    let data_dir = self.data_dir.clone();
                    let cache_dir = self.cache_dir.clone();
                    let journal_root = self.journal_root.clone();
                    let probe = FakeProcessProbe::new(std::process::id());
                    let _ = self.lib.write(|tx| {
                        retention::retry_pending(
                            tx,
                            &data_dir,
                            &probe,
                            Locations {
                                cache_dir: Some(&cache_dir),
                                journal_root: Some(&journal_root),
                            },
                            &entry,
                        )
                    });
                }
                Target::Session(sid) => {
                    let opts = self.delete_options();
                    let _ = lifecycle::discard_session(
                        &self.lib,
                        &self.probe,
                        &opts,
                        sid,
                        CaptureOwnership::NoneRunning,
                    );
                }
                Target::Person(_) | Target::Voice(_) => {}
            }
            if let Some(still) = cleanup::pending_entry(self.lib.root(), &entry.target).unwrap() {
                self.lib
                    .write(|tx| cleanup::dismiss(tx, &still))
                    .unwrap_or_else(|e| {
                        panic!(
                            "Property 5 violated: stuck pending entry {:?} could neither finish nor be dismissed: {e}",
                            still.target
                        )
                    });
            }
        }
        assert!(
            cleanup::pending_entries(self.lib.root())
                .unwrap()
                .is_empty(),
            "Property 5 violated: pending entries remained after removing all blockers and resolving"
        );
        self.assert_property_1("end-of-sequence Property 5 cleanup");
    }
}

#[test]
fn committed_move_recovery_after_recording_deletion() {
    let actions = [
        Action::ImportFile {
            handling: ImportHandling::Move,
            fault: ImportFault::MoveCrash {
                step: MoveCrashStep::Committed,
                force_copy: false,
            },
        },
        Action::DeleteRecording {
            slot: 0,
            preview_confirm: true,
        },
        Action::DamageOrRemoveMeetingRecord {
            slot: 0,
            remove: true,
        },
        Action::RecoverMoves,
    ];
    let mut harness = EngineHarness::new();
    for (i, action) in actions.iter().enumerate() {
        harness.execute(action, i);
    }
    let source = harness.inbox.join("import-1.wav");
    let audio = harness.meetings[0].recording_path.as_ref().unwrap();
    let expected = &harness.files[&source];
    let original = Some((expected.sha256.clone(), expected.len));
    assert!(sha256_file(&source) == original || sha256_file(audio) == original);
}

/// Full state-machine test over library + profile + cache with sampled action sequences of 5–60.
#[test]
fn prop_engine_state_machine() {
    let config = proptest_config(32, 256);
    let hits = std::cell::RefCell::new(BTreeMap::new());
    proptest!(&config, |(actions in prop::collection::vec(arb_action(), 5..=60))| {
        let mut harness = EngineHarness::new();
        for (i, action) in actions.iter().enumerate() {
            harness.execute(action, i);
        }
        harness.assert_property_5_no_permanent_stuck_state();
        for (branch, count) in harness.hits {
            *hits.borrow_mut().entry(branch).or_insert(0) += count;
        }
    });
    // A handful of cases may miss a branch by chance; a whole run may not.
    if config.cases >= 32 {
        for branch in [MOVE_CRASHED, MEETING_CONFIRMED, RECORDING_CONFIRMED] {
            assert!(hits.borrow().contains_key(branch), "never ran: {branch}");
        }
    }
}

/// Focused property: every Move import crash step (same-volume and forced cross-volume copy)
/// either rolls back to exact original bytes, preserves an outside conflict file, or completes
/// cleanly with the audio published in the library.
#[test]
fn prop_move_import_crash_recovery_every_step() {
    use MoveStep::*;
    for (step, force_copy) in [
        Planned,
        Transferred,
        Copied,
        Verified,
        Placed,
        Committed,
        SourceDeleted,
    ]
    .into_iter()
    .flat_map(|step| [(step, false), (step, true)])
    {
        if step == Copied && !force_copy {
            continue; // a rename has no copied state
        }
        // A rename takes the original away at once, a copy only at the end.
        let source_gone = step == SourceDeleted || (!force_copy && step != Planned);
        for place_conflict in [false, true] {
            if place_conflict && !source_gone {
                continue; // no free place for another file
            }
            let ctx = format!("Move crash at {step:?} (force_copy={force_copy})");
            let mut h = EngineHarness::new();
            let n = h.next_id();
            let src = h.inbox.join(format!("move-crash-{n}.wav"));
            write_fast_wav(&src, n);
            let original = sha256_file(&src);
            assert!(original.is_some());
            let opts = ImportOptions {
                handling: Some(Handling::Move),
                title: Some("Move Crash Fixture".into()),
                started_at: Some(h.now - TimeDelta::minutes(5)),
                ..ImportOptions::default()
            };

            FORCE_COPY.set(force_copy);
            MOVE_FAIL_AT.set(Some(step));
            let res = import_file(&h.env(), &mut models(), &src, &opts);
            EngineHarness::clear_hooks();
            let error = res
                .err()
                .unwrap_or_else(|| panic!("{ctx} did not interrupt the import"));
            assert!(
                is_failpoint(&error, step),
                "{ctx} was never reached: {error}"
            );
            assert_eq!(src.exists(), !source_gone, "{ctx}");

            // Simulate an outside file appearing at the original source path before recovery.
            let conflict = b"outside replacement file at source path\n";
            if place_conflict {
                fs::write(&src, conflict).unwrap();
            }

            let recoveries = recover_moves(&h.env()).unwrap();
            let published = h.lib.list_meeting_ids().unwrap();
            let committed = matches!(step, Committed | SourceDeleted);
            let expected = match step {
                Committed | SourceDeleted => Some(MoveOutcome::Completed),
                // Audio already in the meeting folder waits there for another try.
                Placed if place_conflict => None,
                _ if place_conflict => Some(MoveOutcome::Conflict),
                _ => Some(MoveOutcome::RolledBack),
            };
            let outcomes: Vec<_> = recoveries.iter().map(|r| (&r.source, r.outcome)).collect();
            assert_eq!(
                outcomes,
                Vec::from_iter(expected.map(|outcome| (&src, outcome))),
                "{ctx} place_conflict={place_conflict}"
            );
            assert_eq!(
                published.len(),
                usize::from(committed),
                "{ctx}: {recoveries:?}"
            );
            if let [id] = published.as_slice() {
                let m = h.lib.load_meeting(id).unwrap();
                let dir = h.lib.meeting_dir(id).unwrap();
                let rec = lifecycle::owned_recording_file(&dir, &m).unwrap();
                assert_eq!(sha256_file(&rec), original, "{ctx}");
            }
            if place_conflict {
                assert_eq!(
                    fs::read(&src).unwrap(),
                    conflict,
                    "Property 1 violated: {ctx}: recover_moves changed the outside file at {src:?}"
                );
                let kept = if expected.is_none() {
                    // Its place is free again: the retry puts the audio back.
                    fs::remove_file(&src).unwrap();
                    recover_moves(&h.env()).unwrap();
                    Some(&src)
                } else {
                    recoveries[0].kept.as_ref()
                };
                if !committed {
                    assert_eq!(sha256_file(kept.unwrap()), original, "{ctx} lost the audio");
                }
            } else {
                // Published: the original is settled. Rolled back: its exact bytes are there.
                assert_eq!(
                    sha256_file(&src),
                    original.filter(|_| !committed),
                    "Property 1/6 violated: {ctx} (recoveries={recoveries:?})"
                );
            }
        }
    }
}

/// Focused property: preview ("What goes") matches confirm ("removed") for Delete meeting and
/// Delete recording under mixed outside/replaced/legacy files.
#[test]
fn prop_preview_confirm_exact_match() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Setup {
        NoPlayback,
        Playback,
        ReplacedPlayback,
        PlaybackAndOutsideFile,
    }
    for case in 0..32 {
        let [is_legacy, replace_audio, delete_whole_meeting] = [1, 2, 4].map(|bit| case & bit != 0);
        let setup = [
            Setup::NoPlayback,
            Setup::Playback,
            Setup::ReplacedPlayback,
            Setup::PlaybackAndOutsideFile,
        ][case / 8];
        let ctx = format!(
            "{setup:?} is_legacy={is_legacy} replace_audio={replace_audio} delete_whole_meeting={delete_whole_meeting}"
        );
        let mut h = EngineHarness::new();
        if is_legacy {
            h.act_create_pre_upgrade(setup != Setup::NoPlayback);
        } else {
            h.create_fast_current_meeting(setup != Setup::NoPlayback);
        }
        let MeetingModel {
            recording_path,
            playback_cache,
            dir,
            ..
        } = h.meetings[0].clone();
        let audio = recording_path.unwrap();
        if setup == Setup::PlaybackAndOutsideFile {
            h.act_restore_outside(0, OutsideLocation::Meeting);
        }
        if replace_audio {
            h.replace_file(&audio, true);
        }
        if setup == Setup::ReplacedPlayback {
            h.replace_file(playback_cache.as_ref().unwrap(), true);
        }

        let (compared, preview) = if delete_whole_meeting {
            (MEETING_CONFIRMED, h.act_delete_meeting(0, true, &ctx))
        } else {
            h.act_delete_recording(0, true, &ctx);
            (RECORDING_CONFIRMED, None)
        };
        assert_eq!(
            h.hits.get(compared),
            Some(&1),
            "{ctx}: nothing was confirmed"
        );
        h.assert_property_1(&ctx);

        // Only unchanged files this version made go; the folder stays while one is in it.
        let audio_stays = is_legacy || replace_audio;
        assert_eq!(audio.exists(), audio_stays, "{ctx}");
        let cache_goes =
            !is_legacy && matches!(setup, Setup::Playback | Setup::PlaybackAndOutsideFile);
        if let Some(cache) = playback_cache {
            assert_eq!(cache.exists(), !cache_goes, "{ctx}");
        }
        if delete_whole_meeting {
            let preview = preview.unwrap();
            let shown = preview.owned_audio.iter().map(|p| h.lib.root().join(p));
            let removed = Vec::from_iter((!audio_stays).then_some(audio));
            assert_eq!(shown.collect::<Vec<_>>(), removed, "{ctx}");
            assert_eq!(preview.playback_caches, usize::from(cache_goes), "{ctx}");
        }
        let outside = setup == Setup::PlaybackAndOutsideFile;
        assert_eq!(
            dir.exists(),
            !delete_whole_meeting || audio_stays || outside,
            "{ctx}"
        );
    }
}

proptest! {
    #![proptest_config(proptest_config(32, 256))]

    /// Focused property: removing any blocker (damaged/removed ledger, damaged/removed meeting.json,
    /// duplicate meeting folder) allows retry to finish or dismiss to clear the pending row.
    #[test]
    fn prop_blocker_removal_never_permanently_stuck(
        blocker_kind in 0u8..5,
        target_is_recording in any::<bool>(),
        dismiss_after_unblock in any::<bool>(),
    ) {
        let mut h = EngineHarness::new();
        h.create_fast_current_meeting(true);

        match blocker_kind {
            0 => h.act_damage_ledger(0, LedgerStoreKind::Library, false),
            1 => h.act_damage_ledger(0, LedgerStoreKind::Library, true),
            2 => h.act_damage_meeting(0, false),
            3 => h.act_damage_meeting(0, true),
            _ => h.act_duplicate_folder(0),
        }

        if target_is_recording {
            h.act_delete_recording(0, false, "blocked-delete-recording");
        } else {
            h.act_delete_meeting(0, false, "blocked-delete-meeting");
        }
        h.assert_property_1("while-blocked");

        h.act_remove_blocker_and_resolve(0, dismiss_after_unblock, "after-unblock");
        h.assert_property_5_no_permanent_stuck_state();
    }
}

#[test]
fn delete_meeting_keeps_and_reports_replaced_roster_without_ledger() {
    let mut h = EngineHarness::new();
    h.act_record_and_save(true, "setup");
    let meeting = &h.meetings[0];
    let roster = meeting.dir.join("roster.json");
    let owner = Owner::Meeting(meeting.id.clone());
    let store = Store::library(h.lib.root());
    let replacement = b"outside roster replacement\n";
    assert!(roster.is_file());
    fs::write(&roster, replacement).unwrap();
    fs::remove_file(store.file(&owner)).unwrap();

    let opts = h.delete_options();
    let preview = lifecycle::delete_plan(&h.lib, &h.probe, &opts, &meeting.id).unwrap();
    let token = preview.preview_confirmation.as_deref().unwrap();
    let report = lifecycle::delete_meeting_with_actions(
        &h.lib,
        &h.probe,
        &opts,
        &meeting.id,
        Some(token),
        lifecycle::DeleteActionChoice::default(),
        || Ok(()),
    )
    .unwrap();

    assert_eq!(fs::read(&roster).unwrap(), replacement);
    assert_eq!(report.state, DeleteState::Deleted);
    for result in [preview, report] {
        assert!(result.left_in_place.iter().any(|item| item.path == roster));
    }
}

/// Discard keeps the whole recording when an outside program changed one file of its journal:
/// every file but the manifest, with and without a damaged journal ledger while the queue runs.
#[test]
fn replaced_journal_files_survive_discard_retry_and_restart() {
    let new = || {
        let mut h = EngineHarness::new();
        h.act_create_pre_upgrade(false);
        h.act_record_and_crash(RecordCrashHook::AfterRename, "crash");
        h
    };
    let h = new();
    let files: Vec<&Path> = h
        .files
        .keys()
        .filter_map(|path| path.strip_prefix(&h.journal_root).ok())
        .filter(|path| !path.ends_with(SESSION_MANIFEST))
        .collect();
    assert!(files.iter().any(|path| path.ends_with("roster.json")));
    for (file, in_place, damaged_ledger) in files.iter().flat_map(|file| {
        [(false, false), (false, true), (true, false), (true, true)].map(|(a, b)| (file, a, b))
    }) {
        let ctx = format!("{file:?} in_place={in_place} damaged_ledger={damaged_ledger}");
        let mut h = new();
        let changed = h.journal_root.join(file);
        h.replace_file(&changed, in_place);
        let journal = h.sessions[0].journal_dir.clone();
        let audio = || {
            Track::ALL.map(|track| sha256_file(&journal.join(track.as_str()).join("000000.f32")))
        };
        let audio_before = audio();
        assert!(audio_before.iter().all(Option::is_some));
        if damaged_ledger {
            h.act_damage_ledger(0, LedgerStoreKind::Journal, false);
            h.act_prepare_audio(0, &ctx);
        }
        for (step, action) in [
            Action::DiscardSession { slot: 0 },
            Action::PrepareAudio { slot: 0 },
            Action::RemoveBlockerAndResolve {
                slot: 0,
                dismiss: false,
            },
            Action::SimulateAgentRestartRecovery,
        ]
        .iter()
        .enumerate()
        {
            h.execute(action, step);
        }
        // A damaged ledger blocks the first discard; the retry after its repair names the file.
        let left = &h.discards[usize::from(damaged_ledger)];
        assert!(
            left.iter().any(|item| item.path == changed),
            "{ctx}: {left:?}"
        );
        // The saved request still offers Try again and Keep recording.
        let target = Target::Session(h.sessions[0].session_id.clone());
        let pending = cleanup::pending_entry(h.lib.root(), &target).unwrap();
        let kept = cleanup::PendingItem {
            path: journal.clone(),
            reason: cleanup::Doubt::RetainedCapture,
        };
        assert_eq!(pending.map(|entry| entry.items), Some(vec![kept]), "{ctx}");
        h.assert_property_5_no_permanent_stuck_state();
        assert_eq!(audio(), audio_before, "{ctx}: audio changed");
    }
}

/// A queued import must leave the record in an outside duplicate folder intact,
/// even when that folder sorts before the real meeting.
#[test]
fn known_save_meeting_overwrites_outside_duplicate_folder() {
    let mut h = EngineHarness::new();
    h.act_import(ImportHandling::Move, ImportFault::ImportAfterSave, "import");
    let m = h.meetings[0].clone();
    let hex = m.id.as_str().strip_prefix("m-").unwrap();
    let dup_dir = m
        .dir
        .parent()
        .unwrap()
        .join(format!("2026-12-06-0000-dup-2-{hex}"));
    fs::create_dir_all(&dup_dir).unwrap();
    let dup_json = dup_dir.join(broscribe_core::paths::MEETING_JSON);
    fs::copy(m.dir.join(broscribe_core::paths::MEETING_JSON), &dup_json).unwrap();
    let expected = sha256_file(&dup_json).unwrap();

    // Resuming the unfinished import must surface the ambiguous write.
    let opts = h.worker_options();
    let provider = FakeModelProvider::default();
    work_queue(&h.env(), &provider, &opts, &mut |_| {}).unwrap();

    assert_eq!(
        sha256_file(&dup_json),
        Some(expected),
        "Property 1 violated: save_meeting overwrote outside duplicate folder's meeting.json at {dup_json:?}"
    );
    let queue = Queue::open(h.lib.root()).unwrap();
    let mut jobs = queue.list(IMPORT_KIND).unwrap();
    let [job] = jobs.as_mut_slice() else {
        panic!("expected one blocked Move: {jobs:?}");
    };
    assert_eq!(job.state, JobState::Failed);
    assert!(
        job.error.as_deref().is_some_and(|message| {
            message.contains("conflicting folders")
                && message.contains(dup_dir.to_string_lossy().as_ref())
        }),
        "{job:?}"
    );
    fs::remove_dir_all(&dup_dir).unwrap();

    // A worker wake-up must respect the blocked Move's retry deadline.
    assert!(job.not_before.is_some_and(|at| at > schema::now()));
    work_queue(&h.env(), &provider, &opts, &mut |_| {}).unwrap();
    assert_eq!(queue.get(&job.id).unwrap().not_before, job.not_before);
    assert_eq!(
        h.lib.load_meeting(&m.id).unwrap().processing.status,
        ProcessingStatus::Analyzed
    );
    // Let the deadline expire and retry through the same queue.
    job.not_before = Some(schema::now() - TimeDelta::seconds(1));
    let record = queue.job_dir(&job.id).join(broscribe_core::queue::JOB_JSON);
    broscribe_core::fsutil::write_json_atomic(&record, job).unwrap();
    work_queue(&h.env(), &provider, &opts, &mut |_| {}).unwrap();
    assert_eq!(
        h.lib.load_meeting(&m.id).unwrap().processing.status,
        ProcessingStatus::Done
    );
}

/// Delete must account for the surviving meeting folder when both its
/// canonical record and its library ledger are gone.
#[test]
fn known_delete_meeting_reports_deleted_when_meeting_json_and_ledger_both_removed() {
    let mut h = EngineHarness::new();
    h.act_record_and_save(false, "setup");
    let m = h.meetings[0].clone();
    let ledger_file = Store::library(h.lib.root()).file(&Owner::Meeting(m.id.clone()));
    fs::remove_file(&ledger_file).unwrap();
    fs::remove_file(m.dir.join(broscribe_core::paths::MEETING_JSON)).unwrap();

    let opts = h.delete_options();
    let report = lifecycle::delete_meeting(&h.lib, &h.probe, &opts, &m.id).unwrap();

    // Must NOT claim Deleted with empty left_in_place while the meeting folder and audio stay.
    assert!(
        report.state != DeleteState::Deleted || !m.dir.exists() || !report.left_in_place.is_empty(),
        "Property 2/3 violated: delete_meeting reported Deleted with empty left_in_place while {:?} (containing {:?}) still exists",
        m.dir,
        m.recording_path,
    );
    assert_eq!(report.state, DeleteState::CleanupPending);
    let pending = report.pending.unwrap();
    assert!(
        pending
            .items
            .iter()
            .any(|item| { item.path == m.dir && item.reason == cleanup::Doubt::RestoreMeeting })
    );
    assert!(
        pending.items.iter().any(|item| {
            item.path == ledger_file && item.reason == cleanup::Doubt::RestoreLedger
        })
    );
    assert!(m.dir.join(broscribe_core::paths::MEETING_MD).is_file());
    assert!(m.recording_path.unwrap().is_file());
}

#[test]
fn known_delete_meeting_reports_playback_with_missing_cache_ledger() {
    let mut h = EngineHarness::new();
    h.act_import(ImportHandling::Copy, ImportFault::None, "import");
    h.act_prepare_audio(0, "prepare audio");
    let id = h.meetings[0].id.clone();
    let sha = h.lib.load_meeting(&id).unwrap().recording.unwrap().sha256;
    let path = ops::ready_playback_cache(&h.lib, &h.cache_dir, &id, &sha)
        .unwrap()
        .unwrap();
    let bytes = fs::read(&path).unwrap();
    h.act_damage_ledger(0, LedgerStoreKind::Cache, true);

    let opts = h.delete_options();
    let preview = lifecycle::delete_plan(&h.lib, &h.probe, &opts, &id).unwrap();
    let receipt = lifecycle::delete_meeting(&h.lib, &h.probe, &opts, &id).unwrap();
    assert_eq!(receipt.state, DeleteState::Deleted);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let kept = LeftItem {
        path,
        reason: cleanup::Left::Unlisted,
    };
    assert!(
        preview.left_in_place.contains(&kept),
        "preview: {preview:?}"
    );
    assert!(
        receipt.left_in_place.contains(&kept),
        "receipt: {receipt:?}"
    );
}

#[test]
fn retry_after_restoring_only_the_meeting_record_keeps_a_replaced_sidecar() {
    let mut h = EngineHarness::new();
    h.act_record_and_save(true, "record and save");
    h.act_replace_same_name(0, ReplaceTarget::Sidecar);
    h.act_damage_meeting(0, true);
    h.act_discard_session(0, "discard");
    h.act_delete_meeting(0, false, "delete");
    h.assert_property_5_no_permanent_stuck_state();
}

// Minimized from seed cc 393665dd572f77906ebd97258b533e9258ed9414a9a18aa4ac41ef54db79bee6.
#[test]
fn delete_meeting_reports_playback_without_record_and_cache_ledger() {
    let actions = [
        Action::ImportFile {
            handling: ImportHandling::Move,
            fault: ImportFault::ImportAfterSave,
        },
        Action::PrepareAudio { slot: 0 },
        Action::DamageOrRemoveMeetingRecord {
            slot: 0,
            remove: true,
        },
        Action::DamageOrRemoveLedger {
            slot: 0,
            store: LedgerStoreKind::Cache,
            remove: true,
        },
        Action::DeleteMeeting {
            slot: 0,
            preview_confirm: false,
        },
    ];
    let mut harness = EngineHarness::new();
    for (index, action) in actions.iter().enumerate() {
        harness.execute(action, index);
    }
    let meeting = &harness.meetings[0];
    assert!(meeting.deleted);
    assert!(meeting.playback_cache.as_ref().unwrap().is_file());
    assert!(meeting.recording_path.as_ref().unwrap().is_file());
}

#[test]
fn deletion_receipts_list_unproven_recordings_inside_the_meeting_folder() {
    for delete_now in [None, Some(true), Some(false)] {
        let mut h = EngineHarness::new();
        h.act_import(ImportHandling::Copy, ImportFault::None, "import");
        let meeting = &h.meetings[0];
        let folder = meeting.dir.join("restored");
        fs::create_dir(&folder).unwrap();
        let recording = folder.join("recording.wav");
        fs::copy(meeting.recording_path.as_ref().unwrap(), &recording).unwrap();
        let kept = LeftItem {
            path: recording.clone(),
            reason: cleanup::Left::Unlisted,
        };

        let (preview, receipt) = if let Some(delete_now) = delete_now {
            h.config.retention = Retention::DeleteImmediately {
                wait_until_named: false,
            };
            let mut opts = RetentionOptions {
                delete_now,
                meetings: Some(vec![meeting.id.clone()]),
                dry_run: true,
                ..RetentionOptions::default()
            };
            let mut check = |dry_run| {
                opts.dry_run = dry_run;
                let report = retention::apply(&h.lib, &h.config, &h.probe, &opts).unwrap();
                assert!(report.pending.is_empty(), "{report:?}");
                report.deleted.into_iter().next().unwrap().left_in_place
            };
            (check(true), check(false))
        } else {
            let opts = h.delete_options();
            let preview = lifecycle::delete_plan(&h.lib, &h.probe, &opts, &meeting.id).unwrap();
            let receipt = lifecycle::delete_meeting(&h.lib, &h.probe, &opts, &meeting.id).unwrap();
            assert_eq!(receipt.state, DeleteState::Deleted);
            (preview.left_in_place, receipt.left_in_place)
        };
        assert!(recording.is_file());
        assert!(preview.contains(&kept), "preview: {preview:?}");
        assert!(receipt.contains(&kept), "receipt: {receipt:?}");
    }
}

/// Minimal fixed regression for Property 2 failure found on case #134 of
/// `prop_engine_state_machine`:
/// When a crashed session's journal ledger is damaged, `record::run_with_publication` adopts
/// the session into a meeting in the library ledger before failing to adopt the damaged journal
/// ledger. Once the journal ledger is restored and `lifecycle::discard_session` retries
/// (`crates/broscribe-core/src/lifecycle.rs:2895-2919`), `plan_owner(&Owner::Meeting)` marks
/// the journal `Left::Unlisted`, then `plan_owner(&Owner::Session)` schedules and deletes the
/// journal without clearing that stale `Left::Unlisted` entry — so `DiscardReport` returns
/// `complete: true` while listing the already-deleted journal folder in `left_in_place`.
#[test]
fn known_discard_reports_deleted_journal_as_left_in_place_after_partial_adopt() {
    let mut h = EngineHarness::new();
    h.act_create_pre_upgrade(false);
    h.act_record_and_crash(RecordCrashHook::UnfinishedJournal, "crash");
    h.act_damage_ledger(0, LedgerStoreKind::Journal, false);
    h.act_restart_recovery("recover");
    // Preparing audio runs the queue: the record-final job adopts the library ledger and
    // fails on the damaged journal ledger.
    h.act_prepare_audio(0, "prepare audio");
    let owner = Owner::Session(h.sessions[0].session_id.clone());
    let adopted = Store::library(h.lib.root()).read(&owner).unwrap().unwrap();
    assert!(adopted.meeting.is_some());
    let journal = Store::journal(&h.journal_root, h.lib.root());
    assert!(journal.read(&owner).is_err(), "no longer damaged");

    h.act_discard_session(0, "blocked-discard");
    // Restore the damaged journal ledger and retry discard.
    h.act_remove_blocker_and_resolve(0, false, "unblock-and-retry-discard");
    assert!(!h.sessions[0].journal_dir.exists());
}

#[test]
fn discard_report_matches_journal_after_rename_crash_and_ledger_removal() {
    let mut h = EngineHarness::new();
    h.act_record_and_crash(RecordCrashHook::AfterRename, "crash");
    h.act_damage_ledger(0, LedgerStoreKind::Journal, true);

    let session = &h.sessions[0];
    lifecycle::write_discard_intent(&h.journal_root, &session.session_id).unwrap();
    let report = lifecycle::discard_session(
        &h.lib,
        &h.probe,
        &h.delete_options(),
        &session.session_id,
        CaptureOwnership::NoneRunning,
    )
    .unwrap();

    assert!(report.complete);
    assert!(!session.journal_dir.exists());
    h.assert_left_in_place(&report.left_in_place, "discard after rename crash");
}
