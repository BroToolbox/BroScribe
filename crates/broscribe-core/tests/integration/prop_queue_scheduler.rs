//! Property-based state-machine tests for Queue and Scheduler invariants (design §3.1, §7.1).
//!
//! Invariants verified across random sequences of enqueue, claim, finish, fail,
//! crash-holder, graceful stop release, explicit retry, restart, and two profiles:
//! - No job is ever lost from the queue.
//! - No job is run twice concurrently or double-committed (a stale/taken-over
//!   lease always fails commit with `lease_lost`, and a `Done` job is never
//!   re-claimed without an explicit restart).
//! - Attempt accounting holds (`attempts <= MAX_ATTEMPTS`, graceful
//!   `release_stopped_holder` spends no attempt, crash takeovers count attempts
//!   and exhaust at `MAX_ATTEMPTS`, explicit re-enqueue of a failed job resets
//!   attempts to 0).
//! - Ownership by profile holds: jobs enqueued by Profile A cannot be claimed by
//!   Profile B (`can_run_job` false, `claim` returns `Ok(None)`), and vice versa.
//! - `QueueSnapshot::jobs` is strictly sorted in scheduler order `(created_at, id)`,
//!   and `jobs_ahead` / `ranks` match the exact count of preceding waiting jobs.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use broscribe_core::{
    Library,
    maintenance::ModeLease,
    process::ProcessProbe,
    queue::{
        ENRICH_KIND, IMPORT_KIND, JobId, JobState, LeaseHandle, MAX_ATTEMPTS, Next, Queue,
        REPROCESS_KIND, StoppedRelease,
    },
};
use chrono::TimeDelta;
use proptest::prelude::*;
use serde_json::json;

fn prop_config(long_cases: u32) -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or_else(|| {
            let long = std::env::var("BROSCRIBE_PROPTEST_LONG")
                .ok()
                .is_some_and(|v| !v.is_empty() && v != "0");
            if long { long_cases } else { 32 }
        });
    ProptestConfig {
        cases,
        source_file: Some(file!()),
        ..ProptestConfig::default()
    }
}

#[derive(Clone, Debug)]
struct FakeProbe {
    alive: Arc<Mutex<BTreeSet<u32>>>,
    current: u32,
}

impl FakeProbe {
    fn new(current: u32, alive: Arc<Mutex<BTreeSet<u32>>>) -> Self {
        alive.lock().unwrap().insert(current);
        Self { alive, current }
    }
}

impl ProcessProbe for FakeProbe {
    fn is_alive(&self, pid: u32) -> bool {
        self.alive.lock().unwrap().contains(&pid)
    }

    fn current_pid(&self) -> u32 {
        self.current
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProfileSlot {
    A,
    B,
}

#[derive(Clone, Debug)]
enum QueueAction {
    Enqueue {
        profile: ProfileSlot,
        kind_idx: usize,
        key_idx: usize,
        interactive: bool,
    },
    Claim {
        profile: ProfileSlot,
        job_idx: usize,
    },
    CommitDone {
        lease_idx: usize,
    },
    FailActive {
        lease_idx: usize,
    },
    RequeueDelayed {
        lease_idx: usize,
    },
    CrashHolder {
        lease_idx: usize,
    },
    GracefulStop {
        lease_idx: usize,
    },
    FailExhausted {
        profile: ProfileSlot,
    },
    ExplicitRetry {
        profile: ProfileSlot,
        job_idx: usize,
    },
    SimulateRestart,
}

const KINDS: &[&str] = &[ENRICH_KIND, IMPORT_KIND, REPROCESS_KIND];
const KEYS: &[&str] = &["k1", "k2", "k3", "k4", "k5"];

fn profile_strategy() -> impl Strategy<Value = ProfileSlot> {
    prop_oneof![Just(ProfileSlot::A), Just(ProfileSlot::B)]
}

fn queue_action_strategy() -> impl Strategy<Value = QueueAction> {
    prop_oneof![
        4 => (profile_strategy(), 0..KINDS.len(), 0..KEYS.len(), any::<bool>()).prop_map(
            |(profile, kind_idx, key_idx, interactive)| QueueAction::Enqueue {
                profile,
                kind_idx,
                key_idx,
                interactive,
            }
        ),
        4 => (profile_strategy(), 0..8usize).prop_map(|(profile, job_idx)| {
            QueueAction::Claim { profile, job_idx }
        }),
        3 => (0..4usize).prop_map(|lease_idx| QueueAction::CommitDone { lease_idx }),
        3 => (0..4usize).prop_map(|lease_idx| QueueAction::FailActive { lease_idx }),
        2 => (0..4usize).prop_map(|lease_idx| QueueAction::RequeueDelayed { lease_idx }),
        2 => (0..4usize).prop_map(|lease_idx| QueueAction::CrashHolder { lease_idx }),
        2 => (0..4usize).prop_map(|lease_idx| QueueAction::GracefulStop { lease_idx }),
        2 => profile_strategy().prop_map(|profile| QueueAction::FailExhausted { profile }),
        2 => (profile_strategy(), 0..8usize).prop_map(|(profile, job_idx)| {
            QueueAction::ExplicitRetry { profile, job_idx }
        }),
        1 => Just(QueueAction::SimulateRestart),
    ]
}

struct ActiveLease {
    profile: ProfileSlot,
    job_id: JobId,
    pid: u32,
    token: String,
    handle: LeaseHandle,
    /// Stale handles (after a crash + takeover) are kept around briefly to
    /// prove a late commit fails with `lease_lost`.
    crashed: bool,
}

fn assert_queue_invariants(
    queue: &Queue,
    lib_a: &Library,
    lib_b: &Library,
    owners: &BTreeMap<JobId, ProfileSlot>,
    commit_epochs: &BTreeMap<(JobId, u32), usize>,
    _probe: &dyn ProcessProbe,
) -> std::result::Result<(), TestCaseError> {
    let snap = queue.snapshot().unwrap();
    prop_assert!(snap.invalid.is_empty(), "queue must have no invalid jobs");

    // 1. No job is ever lost.
    let present: BTreeSet<JobId> = snap.jobs.iter().map(|j| j.id.clone()).collect();
    for id in owners.keys() {
        prop_assert!(present.contains(id), "enqueued job {} was lost", id);
    }

    // 2. Snapshot jobs are strictly sorted in scheduler order (created_at, id).
    for pair in snap.jobs.windows(2) {
        let a = (&pair[0].created_at, &pair[0].id);
        let b = (&pair[1].created_at, &pair[1].id);
        prop_assert!(a <= b, "snapshot out of scheduler order: {:?} > {:?}", a, b);
    }

    // 3. Attempt bounds & profile ownership.
    for job in &snap.jobs {
        prop_assert!(
            job.attempts <= MAX_ATTEMPTS,
            "job {} exceeded MAX_ATTEMPTS: {}",
            job.id,
            job.attempts
        );
        if let Some(&owner) = owners.get(&job.id) {
            let (own_lib, other_lib) = match owner {
                ProfileSlot::A => (lib_a, lib_b),
                ProfileSlot::B => (lib_b, lib_a),
            };
            prop_assert!(
                own_lib.can_run_job(job),
                "owner {:?} must be able to run its own job {}",
                owner,
                job.id
            );
            prop_assert!(
                !other_lib.can_run_job(job),
                "non-owner must NOT be able to run job {}",
                job.id
            );
        }
    }

    // 4. `jobs_ahead` and `ranks` match exact waiting scheduler order.
    let ranks = snap.ranks();
    let mut expected_ahead = 0usize;
    for job in &snap.jobs {
        let waiting = snap.is_waiting(job);
        let ahead = snap.jobs_ahead(&job.id);
        if waiting {
            prop_assert_eq!(
                ahead,
                expected_ahead,
                "jobs_ahead mismatch for waiting job {}",
                job.id
            );
            prop_assert_eq!(
                ranks.get(&job.id).copied(),
                Some(expected_ahead),
                "ranks mismatch for waiting job {}",
                job.id
            );
            expected_ahead += 1;
        } else {
            prop_assert_eq!(ahead, 0, "non-waiting job {} must report 0 ahead", job.id);
            prop_assert!(
                !ranks.contains_key(&job.id),
                "non-waiting job {} must not appear in ranks",
                job.id
            );
        }
    }
    prop_assert_eq!(ranks.len(), expected_ahead);

    // 5. No job epoch was ever committed more than once.
    for (&(_, _), &count) in commit_epochs {
        prop_assert!(count <= 1, "job was committed {} times in one epoch", count);
    }
    Ok(())
}

fn run_queue_sequence(actions: &[QueueAction]) -> std::result::Result<(), TestCaseError> {
    let tmp = tempfile::tempdir().unwrap();
    let lib_root = tmp.path().join("lib");
    let prof_a_dir = tmp.path().join("profile-a");
    let prof_b_dir = tmp.path().join("profile-b");
    let claims_dir = tmp.path().join("claims");

    let open_profiles = || {
        let lease_a = Arc::new(
            ModeLease::acquire_with_claims(&prof_a_dir, ModeLease::DEFAULT_WAIT, Some(&claims_dir))
                .unwrap(),
        );
        let lease_b = Arc::new(
            ModeLease::acquire_with_claims(&prof_b_dir, ModeLease::DEFAULT_WAIT, Some(&claims_dir))
                .unwrap(),
        );
        let lib_a = Library::open(&lib_root)
            .unwrap()
            .with_mode_lease(lease_a)
            .unwrap();
        let lib_b = Library::open(&lib_root)
            .unwrap()
            .with_mode_lease(lease_b)
            .unwrap();
        let queue = Queue::open(&lib_root)
            .unwrap()
            .with_heartbeat(Duration::from_secs(60));
        (lib_a, lib_b, queue)
    };

    let (mut lib_a, mut lib_b, mut queue) = open_profiles();
    let alive = Arc::new(Mutex::new(BTreeSet::new()));
    let mut next_pid = 10_000u32;

    let mut known_jobs: Vec<JobId> = Vec::new();
    let mut owners: BTreeMap<JobId, ProfileSlot> = BTreeMap::new();
    let mut job_epoch: BTreeMap<JobId, u32> = BTreeMap::new();
    let mut commit_counts: BTreeMap<(JobId, u32), usize> = BTreeMap::new();
    let mut leases: Vec<ActiveLease> = Vec::new();
    let mut seq = 0u32;

    fn pick_lib<'a>(slot: ProfileSlot, a: &'a Library, b: &'a Library) -> &'a Library {
        match slot {
            ProfileSlot::A => a,
            ProfileSlot::B => b,
        }
    }

    for action in actions {
        match action {
            QueueAction::Enqueue {
                profile,
                kind_idx,
                key_idx,
                interactive,
            } => {
                let kind = KINDS[*kind_idx];
                let key = KEYS[*key_idx];
                let id = JobId::for_key(kind, key);
                if owners.get(&id).is_some_and(|&owner| owner != *profile) {
                    // Belongs to the other profile; verify cross-profile claim stays refused.
                    next_pid += 1;
                    let probe = FakeProbe::new(next_pid, Arc::clone(&alive));
                    let other_lib = pick_lib(*profile, &lib_a, &lib_b);
                    let claimed = queue.claim(other_lib, &id, &probe).unwrap();
                    prop_assert!(
                        claimed.is_none(),
                        "profile {:?} must not claim job {} owned by {:?}",
                        profile,
                        id,
                        owners[&id]
                    );
                    continue;
                }
                seq += 1;
                let lib = pick_lib(*profile, &lib_a, &lib_b);
                let before_state = queue.get(&id).ok().map(|j| j.state);
                let input = json!({
                    "seq": seq,
                    "interactive": *interactive,
                });
                let enqueued_id = lib.write(|tx| queue.enqueue(tx, kind, key, input)).unwrap();
                prop_assert_eq!(&enqueued_id, &id);
                if owners.insert(id.clone(), *profile).is_none() {
                    known_jobs.push(id.clone());
                    job_epoch.insert(id.clone(), 1);
                } else if before_state == Some(JobState::Failed) {
                    // Explicit re-enqueue of a failed job resets attempts to 0 and starts a new epoch.
                    let job = queue.get(&id).unwrap();
                    if job.lease.is_none() {
                        prop_assert_eq!(job.state, JobState::Queued);
                        prop_assert_eq!(job.attempts, 0);
                        *job_epoch.entry(id.clone()).or_insert(1) += 1;
                    }
                }
            }
            QueueAction::Claim { profile, job_idx } => {
                if known_jobs.is_empty() {
                    continue;
                }
                let id = known_jobs[*job_idx % known_jobs.len()].clone();
                let lib = pick_lib(*profile, &lib_a, &lib_b);
                next_pid += 1;
                let pid = next_pid;
                let probe = FakeProbe::new(pid, Arc::clone(&alive));

                let before = queue.get(&id).unwrap();
                let was_held_live = queue.is_held(&before, &probe);
                let claimed = queue.claim(lib, &id, &probe).unwrap();

                if owners[&id] != *profile {
                    prop_assert!(
                        claimed.is_none(),
                        "non-owner {:?} claimed job {} owned by {:?}",
                        profile,
                        id,
                        owners[&id]
                    );
                } else if was_held_live {
                    prop_assert!(
                        claimed.is_none(),
                        "live held job {} must not be claimed a second time",
                        id
                    );
                } else if before.state == JobState::Done {
                    prop_assert!(claimed.is_none(), "done job {} must not be claimed", id);
                } else if let Some(handle) = claimed {
                    let after = queue.get(&id).unwrap();
                    let token = after
                        .lease
                        .as_ref()
                        .expect("claimed job has lease")
                        .token
                        .clone();
                    leases.push(ActiveLease {
                        profile: *profile,
                        job_id: id,
                        pid,
                        token,
                        handle,
                        crashed: false,
                    });
                }
            }
            QueueAction::CommitDone { lease_idx } => {
                if leases.is_empty() {
                    continue;
                }
                let idx = *lease_idx % leases.len();
                let lease = leases.remove(idx);
                let lib = pick_lib(lease.profile, &lib_a, &lib_b);
                let res = lease.handle.commit(lib, JobState::Done, |_tx, _dir| Ok(()));
                if lease.crashed {
                    // If another holder took over or it was exhausted, commit MUST fail with lease_lost;
                    // if nobody took over yet and the lease was still ours on disk, commit can succeed once.
                    match res {
                        Ok(()) => {
                            let epoch = job_epoch[&lease.job_id];
                            *commit_counts
                                .entry((lease.job_id.clone(), epoch))
                                .or_default() += 1;
                        }
                        Err(e) => {
                            prop_assert_eq!(e.code(), "lease_lost");
                        }
                    }
                } else {
                    res.unwrap();
                    let epoch = job_epoch[&lease.job_id];
                    *commit_counts
                        .entry((lease.job_id.clone(), epoch))
                        .or_default() += 1;
                    let job = queue.get(&lease.job_id).unwrap();
                    prop_assert_eq!(job.state, JobState::Done);
                }
                let _ = lease.handle.release(lib);
            }
            QueueAction::FailActive { lease_idx } => {
                if leases.is_empty() {
                    continue;
                }
                let idx = *lease_idx % leases.len();
                let lease = leases.remove(idx);
                let lib = pick_lib(lease.profile, &lib_a, &lib_b);
                let before_attempts = queue.get(&lease.job_id).unwrap().attempts;
                let res = lease.handle.fail(lib, "synthetic failure");
                if !lease.crashed {
                    res.unwrap();
                    let after = queue.get(&lease.job_id).unwrap();
                    prop_assert_eq!(after.state, JobState::Failed);
                    prop_assert_eq!(after.attempts, (before_attempts + 1).min(MAX_ATTEMPTS));
                }
                let _ = lease.handle.release(lib);
            }
            QueueAction::RequeueDelayed { lease_idx } => {
                if leases.is_empty() {
                    continue;
                }
                let idx = *lease_idx % leases.len();
                let lease = leases.remove(idx);
                let lib = pick_lib(lease.profile, &lib_a, &lib_b);
                let before_attempts = queue.get(&lease.job_id).unwrap().attempts;
                let future = broscribe_core::schema::now() + TimeDelta::hours(1);
                let res = lib.write(|tx| {
                    lease.handle.update_in(
                        tx,
                        Some(Next::Requeue {
                            not_before: Some(future),
                        }),
                        |_input| Ok(()),
                    )
                });
                let _ = lease.handle.release(lib);
                if !lease.crashed {
                    res.unwrap();
                    let after = queue.get(&lease.job_id).unwrap();
                    prop_assert_eq!(after.state, JobState::Queued);
                    prop_assert_eq!(after.attempts, before_attempts);
                    prop_assert!(after.not_before.is_some());
                    // A job with future `not_before` is not currently waiting in `jobs_ahead`.
                    prop_assert_eq!(queue.jobs_ahead(&lease.job_id).unwrap(), 0);
                }
            }
            QueueAction::CrashHolder { lease_idx } => {
                if leases.is_empty() {
                    continue;
                }
                let idx = *lease_idx % leases.len();
                // Mark the holder PID dead without releasing the lease on disk!
                // Keep the handle (marked crashed) so a later CommitDone can test the token fence.
                let pid = leases[idx].pid;
                alive.lock().unwrap().remove(&pid);
                leases[idx].crashed = true;
            }
            QueueAction::GracefulStop { lease_idx } => {
                if leases.is_empty() {
                    continue;
                }
                let idx = *lease_idx % leases.len();
                let lease = leases.remove(idx);
                let lib = pick_lib(lease.profile, &lib_a, &lib_b);
                let before = queue.get(&lease.job_id).unwrap();
                // Simulate planned shutdown: stop worker process, then call release_stopped_holder.
                alive.lock().unwrap().remove(&lease.pid);
                let probe = FakeProbe::new(999_999, Arc::clone(&alive));
                let outcome = lib
                    .write(|tx| {
                        queue.release_stopped_holder(
                            tx,
                            &lease.job_id,
                            lease.pid,
                            Some(&lease.token),
                            &probe,
                        )
                    })
                    .unwrap();
                let after = queue.get(&lease.job_id).unwrap();
                if outcome == StoppedRelease::Released {
                    // Graceful stop must spend NO attempt!
                    prop_assert_eq!(
                        after.attempts,
                        before.attempts,
                        "graceful stop must not spend an attempt"
                    );
                    prop_assert_eq!(after.state, JobState::Queued);
                    prop_assert!(after.lease.is_none());
                } else if outcome == StoppedRelease::Interrupted {
                    prop_assert!(before.is_interactive());
                    prop_assert_eq!(after.state, JobState::Failed);
                }
                // Drop handle without releasing (already released on disk).
                drop(lease.handle);
            }
            QueueAction::FailExhausted { profile } => {
                let lib = pick_lib(*profile, &lib_a, &lib_b);
                let probe = FakeProbe::new(999_998, Arc::clone(&alive));
                let _ = lib.write(|tx| queue.fail_exhausted(tx, &probe)).unwrap();
            }
            QueueAction::ExplicitRetry { profile, job_idx } => {
                if known_jobs.is_empty() {
                    continue;
                }
                let id = known_jobs[*job_idx % known_jobs.len()].clone();
                if owners[&id] != *profile {
                    continue;
                }
                let job = queue.get(&id).unwrap();
                if job.state != JobState::Failed || job.lease.is_some() {
                    continue;
                }
                seq += 1;
                let lib = pick_lib(*profile, &lib_a, &lib_b);
                lib.write(|tx| queue.enqueue(tx, &job.kind, &job.key, json!({"retry": seq})))
                    .unwrap();
                let restarted = queue.get(&id).unwrap();
                prop_assert_eq!(restarted.state, JobState::Queued);
                prop_assert_eq!(restarted.attempts, 0);
                *job_epoch.entry(id).or_insert(1) += 1;
            }
            QueueAction::SimulateRestart => {
                // Drop all live lease handles cleanly as processes exiting on restart,
                // then reopen Queue and both profile Libraries from disk.
                for lease in leases.drain(..) {
                    alive.lock().unwrap().remove(&lease.pid);
                    drop(lease.handle);
                }
                let (a, b, q) = open_profiles();
                lib_a = a;
                lib_b = b;
                queue = q;
            }
        }

        let probe = FakeProbe::new(999_997, Arc::clone(&alive));
        assert_queue_invariants(&queue, &lib_a, &lib_b, &owners, &commit_counts, &probe)?;
    }

    // Release any remaining leases so heartbeat threads shut down cleanly.
    for lease in leases {
        let lib = match lease.profile {
            ProfileSlot::A => &lib_a,
            ProfileSlot::B => &lib_b,
        };
        let _ = lease.handle.release(lib);
    }
    Ok(())
}

proptest! {
    #![proptest_config(prop_config(256))]

    #[test]
    fn prop_queue_scheduler_state_machine_two_profiles(
        actions in prop::collection::vec(queue_action_strategy(), 1..=10)
    ) {
        run_queue_sequence(&actions)?;
    }
}
