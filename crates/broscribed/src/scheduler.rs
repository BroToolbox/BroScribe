//! Serial job scheduling; child waits and retry delays hold no library lock.
use crate::daemon::{Shared, lock};
use broscribe_core::{
    Result, ops,
    queue::{
        CONFIRM_KIND, DEFAULT_RETRY_BACKOFF, Job, JobId, JobState, MAX_ATTEMPTS, Queue,
        QueueSnapshot, RECORD_FINAL_KIND, RECORD_PROVISIONAL_KIND, StoppedRelease,
        default_retry_delay, is_import_kind,
    },
    schema,
};
use broscribe_ipc::{
    BATCH_JOBS_ENV, Event, JobProgress, NoticeKind, NotificationRequest, StoppedRecordingState,
    WorkerLine,
};
use chrono::{DateTime, FixedOffset};
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::BufReader;

/// The longest retry delay, however many attempts were spent.
const MAX_RETRY_DELAY: Duration = broscribe_core::queue::MAX_RETRY_DELAY;

/// The error of a job given up at the daemon's own attempt limit.
const EXHAUSTED: &str = "worker exhausted its attempts";

/// How long a run waits for its exited worker's last stdout lines.
const DRAIN: Duration = Duration::from_secs(1);

/// Until when `id` waits, if its deadline has not passed.
fn waiting_until(s: &Shared, id: &JobId, now: Instant) -> Option<Instant> {
    let waiting = lock(&s.waiting);
    waiting.get(id).copied().filter(|until| now < *until)
}

/// The delay before a job that spent `attempts` runs again.
fn retry_delay(s: &Shared, attempts: u32) -> Duration {
    if s.cfg.retry_backoff == DEFAULT_RETRY_BACKOFF {
        return default_retry_delay(attempts);
    }
    if attempts == 0 {
        Duration::ZERO
    } else {
        crate::live::backoff(s.cfg.retry_backoff, MAX_RETRY_DELAY, attempts)
    }
}

/// Shared runnable-rank table over one queue snapshot: assigns each currently
/// runnable job (excluding live-held, backoff/`not_before`, `s.waiting`,
/// exhausted/attempt-limit, and the currently reserved worker `running_job_id`)
/// its 0-based runnable position in scheduler order.
struct RunnableRanks {
    ranks: HashMap<JobId, usize>,
    total_runnable: usize,
    next_waiting_in: Option<Duration>,
}

fn compute_runnable_ranks(
    s: &Shared,
    snap: &QueueSnapshot,
    runnable: &HashSet<&JobId>,
    due_moves: &[JobId],
    exhausted: &HashSet<JobId>,
    running_job_id: Option<&str>,
    now: Instant,
) -> RunnableRanks {
    let waiting_map = lock(&s.waiting).clone();
    let mut ranks = HashMap::new();
    let mut next_waiting_in: Option<Duration> = None;
    let ordinary = snap.jobs.iter().filter(|j| {
        runnable.contains(&j.id) && !exhausted.contains(&j.id) && j.attempts < s.cfg.max_attempts
    });
    // As in next(), settle interrupted moves first, even for an exhausted
    // import. A job also eligible for ordinary work occupies only one place.
    for id in due_moves.iter().chain(ordinary.map(|j| &j.id)) {
        if running_job_id == Some(id.as_str()) || ranks.contains_key(id) {
            continue;
        }
        if let Some(&until) = waiting_map.get(id)
            && now < until
        {
            let left = until.saturating_duration_since(now);
            next_waiting_in = Some(next_waiting_in.map_or(left, |w| w.min(left)));
            continue;
        }
        let rank = ranks.len();
        ranks.insert(id.clone(), rank);
    }
    let total_runnable = ranks.len();
    RunnableRanks {
        ranks,
        total_runnable,
        next_waiting_in,
    }
}

/// Single-pass classifier mapping local final recording jobs to their
/// [`StoppedRecordingState`], shared by [`next`], [`rerank_queued_stopped`],
/// and recovery reconciliation so all daemon views agree.
pub(crate) struct StoppedJobClassifier<'a> {
    s: &'a Shared,
    queue: &'a Queue,
    at: DateTime<FixedOffset>,
    runnable: HashSet<JobId>,
    ranks: HashMap<JobId, usize>,
    total_runnable: usize,
    exhausted: HashSet<JobId>,
    running: Option<JobProgress>,
    given_up: u32,
}

/// Collects job IDs that cannot run in a read-only snapshot because they are
/// already exhausted at `MAX_ATTEMPTS` (`pending.exhausted`) or at the
/// daemon-configured `max_attempts` cap without yet being persisted `Failed`.
fn readonly_exhausted_ids(
    s: &Shared,
    snap: &QueueSnapshot,
    pending: &broscribe_core::queue::PendingWork,
    runnable_refs: &HashSet<&JobId>,
) -> HashSet<JobId> {
    let mut exhausted: HashSet<JobId> = pending.exhausted.iter().cloned().collect();
    for j in &snap.jobs {
        if runnable_refs.contains(&j.id)
            && j.attempts >= s.cfg.max_attempts
            && j.state != JobState::Failed
        {
            exhausted.insert(j.id.clone());
        }
    }
    exhausted
}

impl<'a> StoppedJobClassifier<'a> {
    /// Builds a read-only classifier from an existing queue snapshot (no writes
    /// to `.queue` or `s.waiting`), also returning the soonest rank-change wake
    /// deadline if any job is due or waiting.
    pub(crate) fn new_readonly_with_wake(
        s: &'a Shared,
        queue: &'a Queue,
        snap: &QueueSnapshot,
    ) -> (Self, Option<Duration>) {
        let probe = s.probe.as_ref();
        let delay = |attempts| retry_delay(s, attempts);
        let pending = snap.pending_work(probe, &delay);
        let recoveries = queue.pending_move_recoveries(snap, probe);
        let at = snap.at();
        let runnable_refs: HashSet<&JobId> = pending.runnable.iter().collect();
        let exhausted = readonly_exhausted_ids(s, snap, &pending, &runnable_refs);
        let running = lock(&s.jobs).running.clone();
        let now = Instant::now();
        let computed = compute_runnable_ranks(
            s,
            snap,
            &runnable_refs,
            &recoveries.runnable,
            &exhausted,
            running.as_ref().map(|r| r.job_id.as_str()),
            now,
        );
        let next_due = pending
            .next_due_at
            .into_iter()
            .chain(recoveries.next_due_at)
            .min()
            .map(|due| until(at, due));
        let next_wake = match (next_due, computed.next_waiting_in) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let classifier = Self {
            s,
            queue,
            at,
            runnable: pending.runnable.into_iter().collect(),
            ranks: computed.ranks,
            total_runnable: computed.total_runnable,
            exhausted,
            running,
            given_up: s.cfg.max_attempts.min(MAX_ATTEMPTS),
        };
        (classifier, next_wake)
    }

    pub(crate) fn new_readonly(s: &'a Shared, queue: &'a Queue, snap: &QueueSnapshot) -> Self {
        Self::new_readonly_with_wake(s, queue, snap).0
    }

    pub(crate) fn classify(&self, j: &Job) -> Option<StoppedRecordingState> {
        if j.kind != RECORD_FINAL_KIND || crate::daemon::final_job_is_finished(j) {
            return None;
        }
        let probe = self.s.probe.as_ref();
        let state = if self.queue.is_held(j, probe)
            || self
                .running
                .as_ref()
                .is_some_and(|r| r.job_id == j.id.as_str())
        {
            StoppedRecordingState::Running { fraction: None }
        } else if self.exhausted.contains(&j.id) {
            StoppedRecordingState::Failed {
                error: Some(EXHAUSTED.into()),
            }
        } else if j.keeps_file()
            || (j.state == JobState::Failed && (j.attempts >= self.given_up || j.is_interactive()))
        {
            StoppedRecordingState::Failed {
                error: j.error.clone(),
            }
        } else if j.state == JobState::Failed {
            let left = if self.runnable.contains(&j.id) {
                Duration::ZERO
            } else {
                let age = self
                    .at
                    .signed_duration_since(j.updated_at)
                    .to_std()
                    .unwrap_or_default();
                retry_delay(self.s, j.attempts).saturating_sub(age)
            };
            StoppedRecordingState::Retrying {
                attempts: j.attempts,
                retry_in_s: left.as_secs() + u64::from(left.subsec_nanos() > 0),
                error: j.error.clone(),
            }
        } else {
            let queued_ahead = self
                .ranks
                .get(&j.id)
                .copied()
                .unwrap_or(self.total_runnable);
            StoppedRecordingState::Queued {
                ahead: queued_ahead + usize::from(self.running.is_some()),
            }
        };
        Some(state)
    }
}

/// The local stopped recording a final job works on.
fn local_session_of<'a>(s: &Shared, job: &'a Job) -> Option<&'a str> {
    let session = job.key.as_str();
    s.lib
        .matches_recording_job_journal(job, session, &s.cfg.journal_root().join(session))
        .then_some(session)
}

/// How long from `at` until `t`; zero once it passed.
fn until(at: DateTime<FixedOffset>, t: DateTime<FixedOffset>) -> Duration {
    t.signed_duration_since(at).to_std().unwrap_or_default()
}

/// What one read of the queue found.
#[derive(Debug, Default)]
struct Scan {
    /// The job to run now.
    job: Option<Job>,
    /// The voice jobs right behind it that its worker takes too.
    batch: Vec<Job>,
    /// The chosen import needs journal settlement, independent of ASR.
    recover_moves: bool,
    /// Runnable jobs (the chosen one included).
    waiting: usize,
    /// Jobs held back: not before a time, in retry backoff, left waiting by
    /// their worker, or not run while capturing.
    deferred: usize,
    /// How soon a held-back job may become runnable; `None` when none
    /// waits for a time.
    wake_in: Option<Duration>,
    /// Every final recording job not done, by session.
    stopped: HashMap<String, StoppedRecordingState>,
    /// `Shared.retry_gen` observed before the final queue snapshot, fencing
    /// stale scans from overwriting a concurrent `retry_recording`.
    retry_gen: u64,
}

/// What a voice job loads: the meeting's audio and a voice model.
fn voice_of(job: &Job) -> Option<(&str, &str)> {
    let text = |key| job.input.get(key).and_then(serde_json::Value::as_str);
    (job.kind == CONFIRM_KIND).then(|| Some((text("meeting_id")?, text("model")?)))?
}

/// A snapshot of the queue with only the jobs of this agent's profile.
pub(crate) fn own_jobs(s: &Shared, queue: &Queue) -> Result<QueueSnapshot> {
    let mut snap = queue.snapshot()?;
    snap.jobs.retain(|job| s.lib.can_run_job(job));
    Ok(snap)
}

/// One snapshot of the queue: the next job, the counts, the next deadline
/// and the stopped recordings' states. Unreadable job records are left out
/// (the snapshot reports them); they never block healthy jobs.
fn next(s: &Shared) -> Result<Scan> {
    let queue = Queue::open(s.lib.root())?;
    let probe = s.probe.as_ref();
    let delay = |attempts| retry_delay(s, attempts);
    let mut retry_gen = s.retry_gen.load(Ordering::Acquire);
    let mut snap = own_jobs(s, &queue)?;
    let mut pending = snap.pending_work(probe, &delay);
    if !pending.exhausted.is_empty() {
        // Crashed holders whose run was the last attempt: failed for good,
        // then read again so every state below sees it.
        s.lib.write(|tx| queue.fail_exhausted(tx, probe))?;
        retry_gen = s.retry_gen.load(Ordering::Acquire);
        snap = own_jobs(s, &queue)?;
        pending = snap.pending_work(probe, &delay);
    }
    let at = snap.at();
    let recoveries = queue.pending_move_recoveries(&snap, probe);
    let due_moves: HashSet<_> = recoveries.runnable.iter().collect();
    let runnable: HashSet<&JobId> = pending.runnable.iter().collect();
    let recording = s.is_recording();
    let now = Instant::now();
    lock(&s.waiting).retain(|_, until| now < *until);
    let mut scan = Scan {
        wake_in: pending
            .wake_at
            .into_iter()
            .chain(recoveries.wake_at)
            .min()
            .map(|t| until(at, t)),
        retry_gen,
        ..Scan::default()
    };
    let mut exhausted = HashSet::new();
    let mut voice = None;
    for j in &snap.jobs {
        // The queue's own rules decide what may run now (claimable, its
        // lease not held by a live process, `not_before` and the retry delay
        // passed); never a second copy of them.
        let recover = due_moves.contains(&j.id);
        if !recover && !runnable.contains(&j.id) {
            if snap.is_waiting(j)
                || (j.not_before.is_some_and(|t| at < t)
                    && ((!j.is_prepared_import() && j.claimable_state())
                        || queue.has_pending_move_recovery(j)))
            {
                scan.deferred += 1;
            }
            continue;
        }
        if !recover && j.attempts >= s.cfg.max_attempts {
            // The daemon's limit, when below the queue's own.
            if j.state != JobState::Failed
                && s.lib.write(|tx| {
                    queue.fail_at_attempt_limit(tx, j, probe, s.cfg.max_attempts, EXHAUSTED)
                })?
            {
                exhausted.insert(j.id.clone());
            }
            continue;
        }
        if let Some(until) = waiting_until(s, &j.id, now) {
            let left = until.saturating_duration_since(now);
            scan.wake_in = Some(scan.wake_in.map_or(left, |w| w.min(left)));
            scan.deferred += 1;
            continue;
        }
        // Only an explicit durable process-now snapshot may run during capture.
        if recording && j.kind != RECORD_PROVISIONAL_KIND {
            scan.deferred += 1;
            continue;
        }
        scan.waiting += 1;
        // Settle interrupted moves even in a mixed queue. Continuing
        // processing can take hours and the job may hold the only copy.
        if scan.job.is_none() || (recover && !scan.recover_moves) {
            scan.job = Some(j.clone());
            scan.recover_moves = recover;
            scan.batch.clear();
            voice = voice_of(j);
        } else if voice.is_some() && voice_of(j) == voice {
            scan.batch.push(j.clone());
        } else {
            voice = None;
        }
    }
    let running = lock(&s.jobs).running.clone();
    let computed = compute_runnable_ranks(
        s,
        &snap,
        &runnable,
        &recoveries.runnable,
        &exhausted,
        running.as_ref().map(|r| r.job_id.as_str()),
        now,
    );
    let classifier = StoppedJobClassifier {
        s,
        queue: &queue,
        at,
        runnable: pending.runnable.iter().cloned().collect(),
        ranks: computed.ranks,
        total_runnable: computed.total_runnable,
        exhausted,
        running,
        given_up: s.cfg.max_attempts.min(MAX_ATTEMPTS),
    };
    for j in &snap.jobs {
        if j.kind != RECORD_FINAL_KIND || crate::daemon::final_job_is_finished(j) {
            continue;
        }
        let Some(session) = local_session_of(s, j) else {
            continue;
        };
        if let Some(state) = classifier.classify(j) {
            scan.stopped.insert(session.to_owned(), state);
        }
    }
    Ok(scan)
}

/// Read-only rank recalculation for queued stopped recordings while a worker
/// runs or after queue/lifecycle mutations. Never creates `.queue`. Returns
/// `(stopped_changed, next_rank_wake_in)`.
pub(crate) fn rerank_queued_stopped(s: &Shared) -> (bool, Option<Duration>) {
    let queue = match Queue::open_existing(s.lib.root()) {
        Ok(Some(queue)) => queue,
        Ok(None) | Err(_) => return (false, None),
    };
    match rerank(s, &queue) {
        Ok((changed, next_wake, _)) => (changed, next_wake),
        Err(_) => (false, None),
    }
}

/// [`rerank_queued_stopped`], and the jobs waiting in the snapshot it read.
pub(crate) fn rerank_and_pending(s: &Shared) -> Result<(bool, Vec<JobId>)> {
    let queue = Queue::open(s.lib.root())?;
    let (changed, _, snap) = rerank(s, &queue)?;
    Ok((changed, pending(s, &queue, snap)))
}

fn rerank(s: &Shared, queue: &Queue) -> Result<(bool, Option<Duration>, QueueSnapshot)> {
    let rerank_gen = s.rerank_gen.fetch_add(1, Ordering::AcqRel) + 1;
    let scan_retry_gen = s.retry_gen.load(Ordering::Acquire);
    let snap = own_jobs(s, queue)?;
    let (classifier, next_wake) = StoppedJobClassifier::new_readonly_with_wake(s, queue, &snap);
    let mut ranks = HashMap::new();
    for j in &snap.jobs {
        if j.kind != RECORD_FINAL_KIND || crate::daemon::final_job_is_finished(j) {
            continue;
        }
        let Some(session) = local_session_of(s, j) else {
            continue;
        };
        if let Some(StoppedRecordingState::Queued { ahead }) = classifier.classify(j) {
            ranks.insert(session.to_owned(), ahead);
        }
    }
    let (changed, _applied) =
        crate::daemon::update_queued_stopped_ranks(s, rerank_gen, scan_retry_gen, &ranks);
    Ok((changed, next_wake, snap))
}

/// Applies a scan's counts and stopped states; whether to publish the state.
fn apply(s: &Shared, scan: &Scan) -> bool {
    let jobs_changed = {
        let mut state = lock(&s.jobs);
        let changed = state.waiting != scan.waiting || state.deferred != scan.deferred;
        state.waiting = scan.waiting;
        state.deferred = scan.deferred;
        changed
    };
    let restored = crate::daemon::restore_final_verifications(s, &scan.stopped, scan.retry_gen);
    let stopped_changed = crate::daemon::set_stopped_states(s, &scan.stopped, scan.retry_gen);
    // A worker outside the agent sends no events, but its percent may have moved.
    let elsewhere = |state| matches!(state, &StoppedRecordingState::Running { .. });
    jobs_changed || restored || stopped_changed || scan.stopped.values().any(elsewhere)
}

pub(crate) fn restore_stopped(s: &Shared) {
    match next(s) {
        Ok(scan) => {
            apply(s, &scan);
        }
        Err(error) => tracing::warn!(code = error.code(), "restoring stopped recording states"),
    }
}

pub(crate) async fn run(s: Arc<Shared>) {
    while !s.shutdown.is_triggered() {
        let result = tokio::task::spawn_blocking({
            let s = s.clone();
            move || {
                let scan = next(&s)?;
                let changed = apply(&s, &scan);
                if changed && scan.job.is_none() {
                    s.publish_state();
                }
                Ok::<_, broscribe_core::Error>((scan, changed))
            }
        })
        .await;
        // Jobs enqueued by other processes are found at the next poll.
        let mut sleep = s.cfg.poll_every;
        match result {
            Ok(Ok((scan, changed))) => {
                let had_job = scan.job.is_some();
                if let Some(job) = scan.job
                    && run_job(&s, job, scan.batch, scan.recover_moves).await
                {
                    continue;
                }
                if changed && had_job {
                    let s2 = s.clone();
                    let _ = tokio::task::spawn_blocking(move || s2.publish_state()).await;
                }
                if let Some(wake) = scan.wake_in {
                    sleep = sleep.min(wake);
                }
            }
            Ok(Err(e)) => tracing::warn!("queue scheduling failed: {}", e.code()),
            Err(_) => tracing::warn!("queue scheduling task failed"),
        }
        tokio::select! { () = s.shutdown.wait() => break, () = s.kick.notified() => {}, () = tokio::time::sleep(sleep) => {} }
    }
}

fn job_progress(job: &Job, phase: &str, message: Option<String>) -> JobProgress {
    JobProgress {
        job_id: job.id.to_string(),
        kind: job.kind.clone(),
        meeting_id: job.meeting_id(),
        failure_attempt: None,
        phase: phase.into(),
        fraction: None,
        message,
        retention_stop: None,
    }
}

/// Publishes a job's progress. `message` is the worker's own text (counts
/// and phases, never transcript text or names). `local_session` is resolved
/// once on a blocking thread for `RECORD_FINAL_KIND` jobs so per-line progress
/// delivery never re-canonicalizes journal paths.
#[allow(clippy::too_many_arguments)]
fn progress_with_session(
    s: &Shared,
    job: &Job,
    local_session: Option<&str>,
    phase: &str,
    fraction: Option<f64>,
    message: Option<String>,
    failure_attempt: Option<String>,
    retention_stop: Option<broscribe_ipc::RetentionStop>,
) {
    let mut event = job_progress(job, phase, message);
    event.failure_attempt = failure_attempt;
    event.retention_stop = retention_stop;
    // Without the percent: the state reads that from the job's current lease.
    lock(&s.jobs).running = Some(event.clone());
    if job.kind == RECORD_FINAL_KIND
        && matches!(phase, "started" | "progress")
        && let Some(session) = local_session
    {
        // The stopped list follows the run.
        let states = HashMap::from([(
            session.to_owned(),
            StoppedRecordingState::Running { fraction: None },
        )]);
        crate::daemon::set_stopped_states(s, &states, u64::MAX);
    }
    event.fraction = fraction;
    s.bus.publish(Event::JobProgress(event));
    if phase == "progress" && fraction.is_some() {
        s.publish_state();
    }
}

/// How a run of a job ended, as the queue records it afterwards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reconciled {
    Done,
    /// The worker left it unfinished on purpose (a batch waiting for the
    /// rest of its group, a speaker recheck continuing in its next turn),
    /// or the agent stopped it to shut down: no attempt spent.
    Waiting,
    Failed,
}

impl Reconciled {
    fn phase(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Waiting => "waiting",
            Self::Failed => "crashed",
        }
    }
}

/// How a worker child ended.
enum Exit {
    /// It exited on its own (`true`: successfully).
    Exited(bool),
    /// The agent shut down and stopped it (planned): `pid` was the child,
    /// `token` its lease as read while it was still alive.
    Stopped {
        pid: Option<u32>,
        token: Option<String>,
    },
}

/// Ranks the waiting recordings again while a worker runs, and says when that
/// is due next.
fn rank_again(s: &Arc<Shared>) -> tokio::task::JoinHandle<Option<Duration>> {
    let s = s.clone();
    tokio::task::spawn_blocking(move || {
        let (changed, wake) = rerank_queued_stopped(&s);
        if changed {
            s.publish_state();
        }
        wake
    })
}

async fn sleep_or_pending(wake: Option<Duration>) {
    match wake {
        Some(delay) => tokio::time::sleep(delay.max(Duration::from_millis(50))).await,
        None => std::future::pending::<()>().await,
    }
}

enum WaitOutcome {
    Exited(bool),
    Shutdown,
}

/// Releases `jobs.running` (and optionally closes the per-run progress fence)
/// on drop while armed, ensuring a panic during startup or finalization never
/// leaves idle shutdown / library switching reporting busy.
struct ClearRunning<'a> {
    s: &'a Shared,
    progress_active: Option<&'a Mutex<bool>>,
    armed: bool,
}

impl<'a> ClearRunning<'a> {
    fn new(s: &'a Shared, progress_active: Option<&'a Mutex<bool>>) -> Self {
        Self {
            s,
            progress_active,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ClearRunning<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(active) = self.progress_active {
            *lock(active) = false;
        }
        lock(&self.s.jobs).running = None;
    }
}

/// Runs `job`, then the voice jobs of `batch`, in one worker.
async fn run_job(s: &Arc<Shared>, job: Job, batch: Vec<Job>, recover_moves: bool) -> bool {
    let (reserved, local_session, mut next_rank_wake) = tokio::task::spawn_blocking({
        let s = s.clone();
        let job = job.clone();
        move || {
            let started = job_progress(&job, "started", None);
            if !s.reserve_job(started) {
                return (false, None, None);
            }
            let mut clear = ClearRunning::new(&s, None);
            let local_session = (job.kind == RECORD_FINAL_KIND)
                .then(|| local_session_of(&s, &job).map(str::to_owned))
                .flatten();
            let wake = rerank_queued_stopped(&s).1;
            progress_with_session(
                &s,
                &job,
                local_session.as_deref(),
                "started",
                None,
                None,
                None,
                None,
            );
            s.publish_state();
            clear.disarm();
            (true, local_session, wake)
        }
    })
    .await
    .unwrap_or((false, None, None));
    if !reserved {
        return false;
    }
    let id = job.id.to_string();
    let rest: Vec<JobId> = batch.iter().map(|job| job.id.clone()).collect();
    let args: Vec<OsString> = if recover_moves {
        vec![OsString::from("recover-moves")]
    } else {
        vec![OsString::from("run-one"), OsString::from(&id)]
    };
    let spawn_result = {
        let s = s.clone();
        let rest: Vec<&str> = rest.iter().map(JobId::as_str).collect();
        let rest = rest.join(" ");
        tokio::task::spawn_blocking(move || {
            let refs: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
            let mut cmd = s.cfg.worker.tokio_command(s.lib.root(), &refs);
            cmd.env(BATCH_JOBS_ENV, rest);
            cmd.stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::inherit())
                .kill_on_drop(true);
            cmd.spawn()
        })
        .await
    };
    // The worker's current job and its last message, carried into the final
    // event so the result (a speaker recheck's counts) outlives the run.
    let current = Arc::new(Mutex::new((job, None::<String>)));
    // Fences detached `spawn_blocking` progress closures if `reader` is
    // aborted on shutdown or drain timeout: locked before `s.jobs`/`s.stopped`
    // and set to `false` by `finalize` before emitting the terminal event.
    let progress_active = Arc::new(Mutex::new(true));
    let exit = match spawn_result {
        Ok(Ok(mut child)) => {
            let pid = child.id();
            let out = child.stdout.take().expect("piped child stdout");
            // Open while a batch may go on.
            let mut stdin = child.stdin.take().filter(|_| !batch.is_empty());
            let s2 = s.clone();
            let session2 = local_session.clone();
            let active2 = Arc::clone(&progress_active);
            let current2 = Arc::clone(&current);
            let mut reader = tokio::spawn(async move {
                let mut lines = BufReader::new(out);
                while let Ok(Some(line)) = broscribe_platform_native::ipc::read_line(
                    &mut lines,
                    broscribe_ipc::MAX_LINE_BYTES,
                )
                .await
                {
                    // Idle, unknown and non-worker lines are no progress.
                    let Some(line) = WorkerLine::parse(&line) else {
                        continue;
                    };
                    let Some(phase) = line.phase() else {
                        continue;
                    };
                    enum LineTarget {
                        Current { job: Box<Job>, advanced: bool },
                        Sibling { job_id: String, kind: String },
                    }
                    let target = {
                        let mut current = lock(&*current2);
                        match line.job_id.as_deref() {
                            None => {
                                if line.message.is_some() {
                                    current.1 = line.message.clone();
                                }
                                LineTarget::Current {
                                    job: Box::new(current.0.clone()),
                                    advanced: false,
                                }
                            }
                            Some(id) if id == current.0.id.as_str() => {
                                if line.message.is_some() {
                                    current.1 = line.message.clone();
                                }
                                LineTarget::Current {
                                    job: Box::new(current.0.clone()),
                                    advanced: false,
                                }
                            }
                            Some(id) => {
                                if let Some(next) = batch.iter().find(|j| j.id.as_str() == id) {
                                    *current = (next.clone(), line.message.clone());
                                    LineTarget::Current {
                                        job: Box::new(current.0.clone()),
                                        advanced: true,
                                    }
                                } else {
                                    // A discovered peer (such as a manifest
                                    // sibling resumed in the same worker) must
                                    // never overwrite `current`'s message or
                                    // emit under the selected job's ID.
                                    let kind =
                                        line.kind.clone().unwrap_or_else(|| current.0.kind.clone());
                                    LineTarget::Sibling {
                                        job_id: id.to_owned(),
                                        kind,
                                    }
                                }
                            }
                        }
                    };
                    let s3 = s2.clone();
                    let session3 = session2.clone();
                    let active3 = Arc::clone(&active2);
                    match target {
                        LineTarget::Current {
                            job: job3,
                            advanced,
                        } => {
                            let failure_attempt = line
                                .failure_attempt
                                .filter(|_| line.job_id.as_deref() == Some(job3.id.as_str()));
                            let _ = tokio::task::spawn_blocking(move || {
                                let guard = lock(&active3);
                                if !*guard {
                                    return;
                                }
                                progress_with_session(
                                    &s3,
                                    &job3,
                                    session3.as_deref(),
                                    phase,
                                    line.fraction,
                                    line.message,
                                    failure_attempt,
                                    line.retention_stop,
                                );
                            })
                            .await;
                            if advanced {
                                // The next job of a batch no longer stands before
                                // the recordings.
                                s2.rank_wake.notify_one();
                            }
                        }
                        LineTarget::Sibling { job_id, kind } => {
                            let _ = tokio::task::spawn_blocking(move || {
                                let guard = lock(&active3);
                                if !*guard {
                                    return;
                                }
                                let meeting_id = JobId::parse(&job_id)
                                    .ok()
                                    .and_then(|id| {
                                        Queue::open(s3.lib.root()).and_then(|q| q.get(&id)).ok()
                                    })
                                    .and_then(|job| job.meeting_id());
                                s3.bus.publish(Event::JobProgress(JobProgress {
                                    job_id,
                                    kind,
                                    meeting_id,
                                    failure_attempt: line.failure_attempt,
                                    phase: phase.into(),
                                    fraction: line.fraction,
                                    message: line.message,
                                    retention_stop: line.retention_stop,
                                }));
                            })
                            .await;
                        }
                    }
                }
            });
            let outcome = {
                let mut child_wait = std::pin::pin!(child.wait());
                let mut rank = false;
                let mut ranking = None;
                let outcome = loop {
                    if s.is_recording() {
                        // The worker ends after the job that runs.
                        drop(stdin.take());
                    }
                    if rank && ranking.is_none() {
                        rank = false;
                        ranking = Some(rank_again(s));
                    }
                    tokio::select! {
                        st = &mut child_wait => {
                            break WaitOutcome::Exited(st.is_ok_and(|st| st.success()));
                        }
                        () = s.shutdown.wait() => break WaitOutcome::Shutdown,
                        () = s.rank_wake.notified() => rank = true,
                        () = sleep_or_pending(next_rank_wake), if ranking.is_none() => rank = true,
                        // Never awaited alone: a recording must be heard.
                        ranked = async { ranking.as_mut().expect("ranking").await },
                            if ranking.is_some() =>
                        {
                            ranking = None;
                            next_rank_wake = ranked.unwrap_or(next_rank_wake);
                        }
                    }
                };
                if let Some(ranking) = ranking {
                    let _ = ranking.await;
                }
                outcome
            };
            let exit = match outcome {
                WaitOutcome::Exited(success) => Exit::Exited(success),
                WaitOutcome::Shutdown => {
                    // Read while the child is alive, so its PID is nobody
                    // else's and the token names exactly its claim.
                    let token = match pid {
                        Some(pid) => {
                            let s3 = s.clone();
                            let id = lock(&*current).0.id.clone();
                            tokio::task::spawn_blocking(move || holder_token(&s3, &id, pid))
                                .await
                                .ok()
                                .flatten()
                        }
                        None => None,
                    };
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    Exit::Stopped { pid, token }
                }
            };
            // Lines still in the pipe when the child exited are its last
            // words (its `job_done` message); a pipe a grandchild keeps open
            // never holds the run up for long.
            let drained = matches!(exit, Exit::Exited(_))
                && tokio::time::timeout(DRAIN, &mut reader).await.is_ok();
            if !drained {
                reader.abort();
                let _ = reader.await;
            }
            exit
        }
        Ok(Err(_)) | Err(_) => Exit::Exited(false),
    };
    let (job, message) = lock(&*current).clone();
    let s2 = s.clone();
    let job2 = job.clone();
    let complete = tokio::task::spawn_blocking(move || {
        let ended = match exit {
            // A planned stop is no crash: its claim is released without an
            // attempt, and no crash takeover runs.
            Exit::Stopped { pid, token } => {
                let mut ended = release_stopped(&s2, &job2.id, pid, token.as_deref());
                // It may have taken the next job of its batch meanwhile.
                for id in &rest {
                    let released = release_stopped(&s2, id, pid, None);
                    ended = ended.and_then(|ended| released.map(|_| ended));
                }
                ended
            }
            // A recovery worker crash is never a transcription attempt.
            Exit::Exited(false) if recover_moves => {
                lock(&s2.waiting).insert(job2.id.clone(), Instant::now() + s2.cfg.retry_backoff);
                Ok(Reconciled::Failed)
            }
            Exit::Exited(success) => reconcile(&s2, &job2, success),
        }?;
        let failure_attempt = if ended == Reconciled::Failed {
            Queue::open(s2.lib.root())
                .and_then(|queue| queue.get(&job2.id))
                .ok()
                .and_then(|stored| stored.failure_attempt_after(&job2))
        } else {
            None
        };
        Ok::<_, broscribe_core::Error>((ended, failure_attempt))
    })
    .await;
    let (ended, failure_attempt) = match complete {
        Ok(Ok(ended)) => ended,
        Ok(Err(e)) => {
            tracing::warn!("reconciling a worker run failed: {}", e.code());
            (Reconciled::Failed, None)
        }
        Err(_) => (Reconciled::Failed, None),
    };
    let done = ended == Reconciled::Done;
    let s2 = s.clone();
    let job2 = job.clone();
    let active2 = Arc::clone(&progress_active);
    let finalize = tokio::task::spawn_blocking(move || {
        // Close the per-run progress fence first so any in-flight detached
        // reader closure finishes before terminal events and no later one can
        // resurrect `jobs.running` or overwrite stopped-recording state.
        let _clear = ClearRunning::new(&s2, Some(&active2));
        *lock(&active2) = false;
        progress_with_session(
            &s2,
            &job2,
            local_session.as_deref(),
            ended.phase(),
            done.then_some(1.0),
            message,
            failure_attempt,
            None,
        );
        lock(&s2.jobs).running = None;
        if done
            && job2.kind == RECORD_FINAL_KIND
            && let Some(session) = local_session.as_deref()
        {
            let meeting = saved_meeting(&s2, session);
            crate::daemon::recording_saved_as(
                &s2,
                session,
                meeting
                    .as_ref()
                    .map(|m| (m.id.to_string(), m.title.clone())),
            );
            let settings = crate::daemon::config_or_default_shared(&s2.cfg.data_dir)
                .notifications
                .clone();
            if let Some(m) = meeting.filter(|_| settings.transcript_ready) {
                let shown = ready_notification(
                    &m,
                    &s2.cfg.data_dir,
                    s2.lib.root(),
                    settings.show_meeting_title,
                );
                let untitled = settings
                    .show_meeting_title
                    .then(|| ready_notification(&m, &s2.cfg.data_dir, s2.lib.root(), false));
                s2.notify_titled(shown, untitled);
            }
        }
        s2.publish_state();
    })
    .await;
    if finalize.is_err() {
        let s2 = s.clone();
        let active2 = Arc::clone(&progress_active);
        let _ = tokio::task::spawn_blocking(move || {
            *lock(&active2) = false;
            lock(&s2.jobs).running = None;
            s2.publish_state();
        })
        .await;
    }
    true
}

/// The token of job `id`'s lease when process `pid` holds it.
fn holder_token(s: &Shared, id: &JobId, pid: u32) -> Option<String> {
    let job = Queue::open(s.lib.root()).and_then(|q| q.get(id)).ok()?;
    job.lease.filter(|l| l.pid == pid).map(|l| l.token)
}

/// After the agent stopped worker `pid` to shut down: releases its claim of
/// job `id` without counting an attempt (an interactive run is failed for
/// good, never rerun by a worker). A claim it never made, or one another
/// process holds, is left alone.
fn release_stopped(
    s: &Shared,
    id: &JobId,
    pid: Option<u32>,
    token: Option<&str>,
) -> Result<Reconciled> {
    let Some(pid) = pid else {
        return Ok(Reconciled::Waiting);
    };
    let queue = Queue::open(s.lib.root())?;
    let released = s
        .lib
        .write(|tx| queue.release_stopped_holder(tx, id, pid, token, s.probe.as_ref()))?;
    Ok(match released {
        StoppedRelease::Interrupted => Reconciled::Failed,
        StoppedRelease::HolderAlive => {
            tracing::warn!("a stopped worker's PID is alive again; its lease is left to go stale");
            Reconciled::Waiting
        }
        StoppedRelease::Released | StoppedRelease::NotHeld => Reconciled::Waiting,
    })
}

fn reconcile(s: &Shared, old: &Job, success: bool) -> Result<Reconciled> {
    let queue = Queue::open(s.lib.root())?;
    let current = match queue.get(&old.id) {
        Ok(j) => j,
        Err(broscribe_core::Error::NotFound(_)) if success => return Ok(Reconciled::Done),
        Err(e) => return Err(e),
    };
    if current.state == JobState::Done {
        lock(&s.waiting).remove(&old.id);
        return Ok(Reconciled::Done);
    }
    // Another worker may have won the lease between selection and spawn.
    if queue.is_held(&current, s.probe.as_ref()) {
        return Ok(Reconciled::Waiting);
    }
    if success {
        // A clean recovery can put the source back. The worker succeeded
        // but the import failed, with nothing left for a worker to retry.
        if is_import_kind(&current.kind)
            && current.state == JobState::Failed
            && !current.claimable_state()
            && !queue.has_pending_move_recovery(&current)
        {
            lock(&s.waiting).remove(&old.id);
            return Ok(Reconciled::Failed);
        }
        // A worker that exits cleanly without completing the job left it
        // waiting on purpose: no attempt is spent, and it is offered again
        // after a delay instead of right away.
        lock(&s.waiting).insert(old.id.clone(), Instant::now() + s.cfg.retry_backoff);
        return Ok(Reconciled::Waiting);
    }
    if current.lease.is_some() {
        if matches!(current.state, JobState::Running | JobState::Analyzed)
            && !s
                .lib
                .write(|tx| queue.fail_crashed_holder(tx, &current, s.probe.as_ref()))?
        {
            return Ok(match queue.get(&old.id) {
                Ok(job) if job.state == JobState::Done => Reconciled::Done,
                _ => Reconciled::Waiting,
            });
        }
    } else if current.state == JobState::Queued
        && current.attempts == 0
        && current.updated_at != old.updated_at
    {
        // A claim always leaves Queued, so the run restarted the job on
        // purpose (an automatic deletion's restarted save): no crash.
        return Ok(Reconciled::Waiting);
    } else if current.updated_at == old.updated_at || current.state != JobState::Failed {
        // The child crashed before claiming (plain claims count nothing) or
        // after releasing the job unfinished: either way the crash consumes
        // an attempt, recorded as a failure.
        let message = if current.updated_at == old.updated_at {
            "worker exited without completing the job"
        } else {
            "worker crashed"
        };
        if let Some(lease) = queue.claim(&s.lib, &old.id, s.probe.as_ref())? {
            lease.fail(&s.lib, message)?;
            lease.release(&s.lib)?;
        }
    }
    Ok(Reconciled::Failed)
}

/// The saved meeting proved by this profile's capture or final job.
fn saved_meeting(s: &Shared, session_id: &str) -> Option<schema::Meeting> {
    broscribe_core::lifecycle::session_meetings(&s.lib, &s.cfg.journal_root(), session_id)
        .ok()?
        .into_iter()
        .find(|meeting| meeting.processing.status == schema::ProcessingStatus::Done)
}

/// The speakers of `meeting` still waiting for a name, as the meeting shows
/// them: a merged group counts once (through its kept speaker), and one
/// dismissed from review ("Can't tell") no longer waits.
fn speakers_needing_name(meeting: &schema::Meeting) -> usize {
    ops::effective_speakers(meeting)
        .filter(|speaker| speaker.named_person().is_none())
        .filter(|speaker| !ops::review_dismissed(meeting, speaker.id))
        .count()
}

/// "Final transcript ready" for the meeting final job `job` saved. The
/// meeting's title goes in the body only, in the curly quotes user-supplied
/// text gets inside a sentence; `show_title` false replaces it before the
/// notice is built, so no snapshot or fallback ever holds it.
fn ready_notification(
    meeting: &schema::Meeting,
    data: &Path,
    library: &Path,
    show_title: bool,
) -> NotificationRequest {
    use broscribe_ipc::recording_words::{UNTITLED_MEETING, visible_meeting_title};
    let title = visible_meeting_title(meeting.title.as_deref(), show_title);
    let name = title.unwrap_or(UNTITLED_MEETING);
    let speakers = speakers_needing_name(meeting);
    let body = match speakers {
        0 => format!("No speakers left to review in “{name}”."),
        1 => format!("1 speaker in “{name}” needs a name."),
        n => format!("{n} speakers in “{name}” need a name."),
    };
    NotificationRequest {
        id: NotificationRequest::final_transcript_id(data, library, &meeting.id),
        notice: Some(NoticeKind::FinalTranscript {
            title: title.map(str::to_owned),
            speakers,
        }),
        title: broscribe_platform_native::NativePlatform::notification_title(
            "Final Transcript Ready",
            "Final transcript ready",
        ),
        body,
        actions: Vec::new(),
        meeting_id: Some(meeting.id.to_string()),
    }
}

fn pending(shared: &Shared, queue: &Queue, snap: QueueSnapshot) -> Vec<JobId> {
    let recoveries = queue.pending_move_recoveries(&snap, shared.probe.as_ref());
    let due_moves: HashSet<_> = recoveries.runnable.into_iter().collect();
    snap.jobs
        .into_iter()
        .filter(|job| {
            due_moves.contains(&job.id)
                || (!job.is_prepared_import()
                    && job.is_claimable()
                    && job.attempts < shared.cfg.max_attempts)
        })
        .map(|job| job.id)
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use broscribe_platform::fakes::FakeProcessProbe;

    fn pending(s: &Shared) -> Result<Vec<JobId>> {
        rerank_and_pending(s).map(|(_, ids)| ids)
    }

    struct Engine;
    impl broscribe_ipc::CaptureEngine for Engine {
        fn start(
            &self,
            _: broscribe_ipc::SessionConfig,
            _: broscribe_ipc::CaptureOutputs,
        ) -> Result<Box<dyn broscribe_ipc::SessionHandle>> {
            Err(broscribe_core::Error::Unsupported(
                "no synthetic capture requested".into(),
            ))
        }
        fn recover_orphans(
            &self,
            _: &std::path::Path,
            _: &std::path::Path,
        ) -> Result<broscribe_ipc::OrphanRecovery> {
            Ok(broscribe_ipc::OrphanRecovery::default())
        }
    }

    fn daemon_with(tmp: &std::path::Path, worker: crate::WorkerCommand) -> crate::Daemon {
        let mut cfg = crate::DaemonConfig::new(
            tmp.join("library"),
            tmp.join("data"),
            tmp.join("cache"),
            worker,
        );
        cfg.data_dir_overridden = true;
        crate::Daemon::new(
            cfg,
            Arc::new(Engine),
            Arc::new(FakeProcessProbe::new(std::process::id())),
            Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &tmp.join("data"),
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
        )
        .unwrap()
    }

    pub(crate) fn daemon(tmp: &std::path::Path) -> crate::Daemon {
        daemon_with(tmp, crate::WorkerCommand::new("/bin/false"))
    }

    #[test]
    fn scan_cannot_fail_a_job_completed_after_the_snapshot() {
        use broscribe_platform::ProcessProbe;

        #[derive(Default)]
        struct ScanProbe(Mutex<Option<Box<dyn FnOnce() + Send>>>);
        impl ProcessProbe for ScanProbe {
            fn is_alive(&self, pid: u32) -> bool {
                if let Some(complete) = lock(&self.0).take() {
                    complete();
                }
                pid == self.current_pid()
            }
            fn current_pid(&self) -> u32 {
                std::process::id()
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let mut daemon = daemon(tmp.path());
        let probe = Arc::new(ScanProbe::default());
        let shared = Arc::get_mut(&mut daemon.shared).unwrap();
        shared.cfg.max_attempts = 1;
        shared.cfg.retry_backoff = Duration::ZERO;
        shared.probe = probe.clone();
        let lib = &shared.lib;
        let queue = Queue::open(lib.root()).unwrap();
        let enqueue = |key| {
            lib.write(|tx| queue.enqueue(tx, "synthetic", key, serde_json::json!({})))
                .unwrap()
        };
        let id = enqueue("late-completion");
        let lease = queue.claim(lib, &id, &*probe).unwrap().unwrap();
        lease.fail(lib, "first attempt").unwrap();
        lease.release(lib).unwrap();
        queue
            .claim(lib, &id, &*probe)
            .unwrap()
            .unwrap()
            .release(lib)
            .unwrap();
        // Inspecting a different job's lease happens after the snapshot.
        let _other = queue
            .claim(lib, &enqueue("other"), &*probe)
            .unwrap()
            .unwrap();
        let (worker_lib, worker_queue, worker_id) = (lib.clone(), queue.clone(), id.clone());
        *lock(&probe.0) = Some(Box::new(move || {
            let worker = FakeProcessProbe::new(std::process::id());
            let lease = worker_queue
                .claim(&worker_lib, &worker_id, &worker)
                .unwrap()
                .unwrap();
            lease
                .commit(&worker_lib, JobState::Done, |_, _| Ok(()))
                .unwrap();
            lease.release(&worker_lib).unwrap();
        }));

        next(shared).unwrap();
        assert_eq!(queue.get(&id).unwrap().state, JobState::Done);
    }

    #[tokio::test]
    async fn stopped_recording_waits_until_its_job_is_reserved() {
        use broscribe_ipc::{Call, Request};

        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path());
        d.finish_startup();
        let connection = d.connect();
        connection
            .handle(Request::new(Call::LibrarySwitchAcquire))
            .await
            .outcome
            .unwrap();
        let lib = &d.shared.lib;
        let queue = Queue::open(lib.root()).unwrap();
        let session = "synthetic-session";
        lib.write(|tx| {
            queue.enqueue(
                tx,
                RECORD_FINAL_KIND,
                session,
                serde_json::json!({
                    "session_id": session, "journal_dir": d.shared.cfg.journal_root().join(session),
                }),
            )
        })
        .unwrap();

        let scan = next(&d.shared).unwrap();
        assert_eq!(
            scan.stopped[session],
            StoppedRecordingState::Queued { ahead: 0 }
        );
        let candidate = scan.job.unwrap();
        assert!(
            !d.shared
                .reserve_job(job_progress(&candidate, "started", None))
        );
        connection.disconnect().await;
        assert!(
            d.shared
                .reserve_job(job_progress(&candidate, "started", None))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn published_states_show_the_percent_of_the_current_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path());
        let lib = &d.shared.lib;
        let session = "s-20260108-100000-cafe";
        let queue = Queue::open(lib.root())
            .unwrap()
            .with_heartbeat(Duration::from_millis(5));
        let id = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    serde_json::json!({
                        "session_id": session, "journal_dir": d.shared.cfg.journal_root().join(session),
                    }),
                )
            })
            .unwrap();
        lock(d.shared.test_stopped())
            .entries
            .push(broscribe_ipc::StoppedRecording {
                session_id: session.into(),
                title: None,
                tags: Vec::new(),
                stopped_at: chrono::Utc::now(),
                stop_reason: None,
                frozen_journal_folder: None,
                state: StoppedRecordingState::Queued { ahead: 0 },
            });
        // Another process holds the job now and stored 5 %. The event comes
        // from the worker it replaced.
        let probe = d.shared.probe.as_ref();
        let lease = queue.claim(lib, &id, probe).unwrap().unwrap();
        let (sender, stored) = std::sync::mpsc::channel();
        let listener = Arc::new(sender);
        lease.report_to(&listener);
        lease.advance(5);
        stored.recv_timeout(Duration::from_secs(10)).unwrap();

        let job = queue.get(&id).unwrap();
        let events = d.subscribe();
        progress_with_session(
            &d.shared,
            &job,
            Some(session),
            "progress",
            Some(0.4),
            None,
            None,
            None,
        );
        let expected = StoppedRecordingState::Running {
            fraction: Some(0.05),
        };
        let states: Vec<_> = std::iter::from_fn(|| events.try_next())
            .filter_map(|event| match event {
                Event::State(state) => Some(*state),
                _ => None,
            })
            .chain([d.shared.state()])
            .collect();
        assert_eq!(states.len(), 2, "the event publishes the state");
        for state in states {
            assert_eq!(state.jobs.running.unwrap().fraction, Some(0.05));
            assert_eq!(state.stopped[0].state, expected);
        }
        let done = Some(1.0);
        progress_with_session(
            &d.shared,
            &job,
            Some(session),
            "done",
            done,
            None,
            None,
            None,
        );
        let state = |event| matches!(event, Event::State(_));
        assert!(!std::iter::from_fn(|| events.try_next()).any(state));

        // Without the agent's own worker no event comes: each scan publishes.
        lock(&d.shared.jobs).running = None;
        let scans = tokio::spawn(run(d.shared.clone()));
        for percent in [5, 60] {
            if lease.advance(percent) {
                stored.recv_timeout(Duration::from_secs(10)).unwrap();
                d.shared.kick.notify_one();
            }
            let expected = StoppedRecordingState::Running {
                fraction: Some(f64::from(percent) / 100.0),
            };
            let shown = async {
                while !matches!(events.try_next(), Some(Event::State(s)) if s.stopped[0].state == expected)
                {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(10), shown)
                .await
                .unwrap_or_else(|_| panic!("{percent} % was never published"));
        }
        scans.abort();
        // Nobody holds it any more: no percent.
        lease.release(lib).unwrap();
        let expected = StoppedRecordingState::Running { fraction: None };
        assert_eq!(d.shared.state().stopped[0].state, expected);
    }

    /// A synthetic worker with equivalent bodies for each platform.
    fn script_worker(dir: &std::path::Path, sh: &str, ps: &str) -> crate::WorkerCommand {
        #[cfg(unix)]
        {
            let _ = ps;
            let path = dir.join("worker.sh");
            broscribe_platform::fakes::write_script(&path, format!("#!/bin/sh\n{sh}\n"));
            crate::WorkerCommand::new(path)
        }
        #[cfg(windows)]
        {
            let _ = (dir, sh);
            crate::WorkerCommand {
                program: std::path::PathBuf::from(
                    std::env::var_os("SystemRoot").expect("Windows system directory"),
                )
                .join("System32/WindowsPowerShell/v1.0/powershell.exe"),
                prefix: [
                    "-NoLogo".into(),
                    "-NoProfile".into(),
                    "-NonInteractive".into(),
                    "-InputFormat".into(),
                    "None".into(),
                    "-Command".into(),
                    // The daemon appends worker arguments; these synthetic
                    // bodies deliberately ignore them, as the Unix scripts do.
                    format!("& {{ {ps} }} #").into(),
                ]
                .into(),
                data_dir_override: None,
            }
        }
    }

    /// A done meeting saved from recording `session` and its final job.
    fn saved_recording(daemon: &crate::Daemon, session: &str) -> (JobId, schema::Meeting) {
        let lib = &daemon.shared.lib;
        let mut meeting = schema::Meeting::new(
            lib.new_meeting_id().unwrap(),
            schema::Source::Recording,
            schema::now(),
        );
        meeting.source_id = Some(format!("recording:{session}"));
        meeting.processing.status = schema::ProcessingStatus::Done;
        let queue = Queue::open(lib.root()).unwrap();
        let id = lib
            .write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    serde_json::json!({ "session_id": session,
                        "journal_dir": daemon.shared.cfg.journal_root().join(session) }),
                )
            })
            .unwrap();
        std::fs::write(
            queue
                .job_dir(&id)
                .join(broscribe_core::lifecycle::RECORD_MEETING_ID_FILE),
            meeting.id.as_str(),
        )
        .unwrap();
        // The record job's publication makes its folder the meeting's.
        broscribe_core::ledger::Store::library(lib.root())
            .adopt(session, &meeting.id)
            .unwrap();
        (id, meeting)
    }

    #[test]
    fn queue_scan_leaves_removal_pending_after_the_holder_releases() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path());
        let s = &d.shared;
        let (job, meeting) = saved_recording(&d, "s-synthetic-wait");
        let q = Queue::open(s.lib.root()).unwrap();
        let live = q.claim(&s.lib, &job, s.probe.as_ref()).unwrap().unwrap();
        let opts = broscribe_core::lifecycle::DeleteOptions {
            journal_root: s.cfg.journal_root(),
            cache_dir: Some(s.cfg.cache_dir.clone()),
        };
        let report =
            broscribe_core::lifecycle::delete_meeting(&s.lib, s.probe.as_ref(), &opts, &meeting.id)
                .unwrap();
        assert!(report.pending.is_some());
        next(s).unwrap();
        assert!(s.lib.meeting_exists(&meeting.id).unwrap());
        live.commit(&s.lib, JobState::Done, |_, _| Ok(())).unwrap();
        live.release(&s.lib).unwrap();
        next(s).unwrap();
        assert!(s.lib.meeting_exists(&meeting.id).unwrap());
    }

    /// The job progress events published for job `id`, as `(phase,
    /// fraction, message)`.
    fn progress_of(
        events: &crate::bus::Subscriber,
        id: &JobId,
    ) -> Vec<(String, Option<f64>, Option<String>)> {
        std::iter::from_fn(|| events.try_next())
            .filter_map(|e| match e {
                Event::JobProgress(p) if p.job_id == id.as_str() => {
                    Some((p.phase, p.fraction, p.message))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn job_progress_carries_the_queue_meeting_id_without_its_title() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path());
        let events = daemon.subscribe();
        let (_, meeting) = saved_recording(&daemon, "synthetic-progress");
        let library = &daemon.shared.lib;
        let queue = Queue::open(library.root()).unwrap();
        let id = library
            .write(|tx| {
                queue.enqueue(tx, "enrich", meeting.id.as_str(),
            serde_json::json!({"meeting_id": meeting.id, "title": "Synthetic telescope review"}))
            })
            .unwrap();
        for phase in ["started", "progress", "failed"] {
            let job = queue.get(&id).unwrap();
            progress_with_session(&daemon.shared, &job, None, phase, None, None, None, None);
            let event = events.try_next().unwrap();
            let Event::JobProgress(job) = event else {
                panic!("expected job progress")
            };
            assert_eq!(job.meeting_id.as_ref(), Some(&meeting.id));
            assert_eq!(job.phase, phase);
            assert_eq!(job.message, None);
        }
    }

    #[tokio::test]
    async fn record_final_notification_opens_meeting_and_clears_pending_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path());
        let _subscriber = daemon.subscribe();
        let (_, meeting) = saved_recording(&daemon, "synthetic");
        let saved = saved_meeting(&daemon.shared, "synthetic").unwrap();
        let notification = ready_notification(
            &saved,
            &daemon.shared.cfg.data_dir,
            daemon.shared.lib.root(),
            true,
        );
        assert!(notification.actions.is_empty());
        assert_eq!(
            notification.meeting_id.as_deref(),
            Some(meeting.id.as_str())
        );
        daemon.shared.notify(notification.clone());
        assert_eq!(daemon.state().pending_notifications.len(), 1);
        let response = daemon
            .handle(broscribe_ipc::Request::new(
                broscribe_ipc::Call::NotificationAction {
                    notification_id: notification.id.clone(),
                    action: "open".into(),
                },
            ))
            .await
            .outcome
            .unwrap();
        assert_eq!(response["meeting_id"], meeting.id.as_str());
        assert!(daemon.state().pending_notifications.is_empty());

        // The focused meeting consumes the same pending row without routing.
        daemon.shared.notify(notification.clone());
        let response = daemon
            .handle(broscribe_ipc::Request::new(
                broscribe_ipc::Call::NotificationAction {
                    notification_id: notification.id,
                    action: "dismiss".into(),
                },
            ))
            .await
            .outcome
            .unwrap();
        assert_eq!(response["dismissed"], true);
        assert!(daemon.state().pending_notifications.is_empty());
    }

    /// A meeting titled `title` with speakers S1…, each set up by
    /// `speakers[i]`.
    fn meeting_with(title: Option<&str>, speakers: &[fn(&mut schema::Speaker)]) -> schema::Meeting {
        let mut meeting = schema::Meeting::new(
            broscribe_core::MeetingId::parse("m-0000aa").unwrap(),
            schema::Source::Recording,
            schema::now(),
        );
        meeting.title = title.map(str::to_owned);
        for (i, set_up) in speakers.iter().enumerate() {
            let mut speaker = schema::Speaker::new(sid(i as u32 + 1), "system");
            set_up(&mut speaker);
            meeting.speakers.push(speaker);
        }
        meeting
    }

    /// "Final transcript ready" for [`meeting_with`]'s meeting.
    fn announced(
        title: Option<&str>,
        speakers: &[fn(&mut schema::Speaker)],
    ) -> NotificationRequest {
        ready_notification(
            &meeting_with(title, speakers),
            Path::new("data"),
            Path::new("library"),
            true,
        )
    }

    fn sid(n: u32) -> broscribe_core::SpeakerId {
        broscribe_core::SpeakerId::new(n).unwrap()
    }

    fn unnamed(_: &mut schema::Speaker) {}
    fn suggested(speaker: &mut schema::Speaker) {
        speaker.assignment = schema::Assignment::Suggested;
        speaker.person_id = Some(person("p-0000a1"));
    }
    fn confirmed(speaker: &mut schema::Speaker) {
        speaker.assignment = schema::Assignment::Confirmed;
        speaker.person_id = Some(person("p-0000a2"));
    }
    fn automatic(speaker: &mut schema::Speaker) {
        speaker.assignment = schema::Assignment::Auto;
        speaker.person_id = Some(person("p-0000a3"));
    }
    fn dismissed(speaker: &mut schema::Speaker) {
        speaker.review_dismissed_at = Some(schema::now());
    }
    fn person(id: &str) -> broscribe_core::PersonId {
        broscribe_core::PersonId::parse(id).unwrap()
    }

    #[test]
    fn final_transcript_notification_counts_speakers_and_names_the_meeting() {
        let every = announced(Some("Weekly sync"), &[confirmed, automatic]);
        assert_eq!(
            every.title,
            broscribe_platform_native::NativePlatform::notification_title(
                "Final Transcript Ready",
                "Final transcript ready"
            )
        );
        assert_eq!(every.body, "No speakers left to review in “Weekly sync”.");
        // No speakers at all is the same sentence, never "0 speakers".
        assert_eq!(
            announced(Some("Weekly sync"), &[]).body,
            "No speakers left to review in “Weekly sync”."
        );
        // A suggestion is not a name yet.
        assert_eq!(
            announced(Some("Weekly sync"), &[confirmed, suggested]).body,
            "1 speaker in “Weekly sync” needs a name."
        );
        assert_eq!(
            announced(Some("Weekly sync"), &[unnamed, confirmed, suggested]).body,
            "2 speakers in “Weekly sync” need a name."
        );
        assert_eq!(
            announced(
                Some("Weekly sync"),
                &[unnamed as fn(&mut schema::Speaker); 12]
            )
            .body,
            "12 speakers in “Weekly sync” need a name."
        );
        for notification in [
            announced(Some("Weekly sync"), &[]),
            announced(Some("Weekly sync"), &[unnamed]),
            announced(None, &[unnamed, unnamed]),
        ] {
            assert_eq!(
                notification.title,
                broscribe_platform_native::NativePlatform::notification_title(
                    "Final Transcript Ready",
                    "Final transcript ready"
                )
            );
            assert!(notification.actions.is_empty());
            assert_eq!(notification.meeting_id.as_deref(), Some("m-0000aa"));
            assert!(notification.id.starts_with("final-"));
            assert!(notification.id.ends_with("-m-0000aa"));
        }
    }

    #[test]
    fn final_transcript_notification_calls_a_meeting_without_title_untitled() {
        for title in [None, Some(""), Some("   "), Some("\t\n")] {
            assert_eq!(
                announced(title, &[unnamed, unnamed]).body,
                "2 speakers in “Untitled meeting” need a name.",
                "{title:?}"
            );
            assert_eq!(
                announced(title, &[unnamed]).body,
                "1 speaker in “Untitled meeting” needs a name.",
                "{title:?}"
            );
            assert_eq!(
                announced(title, &[confirmed]).body,
                "No speakers left to review in “Untitled meeting”.",
                "{title:?}"
            );
        }
        // Space around a title is not shown inside the quotes.
        assert_eq!(
            announced(Some("  Weekly sync "), &[unnamed]).body,
            "1 speaker in “Weekly sync” needs a name."
        );
    }

    #[test]
    fn final_transcript_notification_leaves_out_speakers_dismissed_from_review() {
        assert_eq!(
            announced(Some("Weekly sync"), &[unnamed, dismissed, confirmed]).body,
            "1 speaker in “Weekly sync” needs a name."
        );
        assert_eq!(
            announced(Some("Weekly sync"), &[unnamed, unnamed, dismissed]).body,
            "2 speakers in “Weekly sync” need a name."
        );
        // Nobody is left waiting: the dismissed ones are not counted as
        // needing a name.
        assert_eq!(
            announced(Some("Weekly sync"), &[dismissed, dismissed, confirmed]).body,
            "No speakers left to review in “Weekly sync”."
        );
    }

    /// `show_meeting_title` off replaces the title before the notice exists.
    #[test]
    fn hidden_titles_never_reach_the_final_transcript_notice() {
        let meeting = meeting_with(Some("Synthetic secret sync"), &[unnamed]);
        let notice = ready_notification(&meeting, Path::new("data"), Path::new("library"), false);
        assert_eq!(notice.body, "1 speaker in “Untitled meeting” needs a name.");
        assert_eq!(
            notice.notice,
            Some(NoticeKind::FinalTranscript {
                title: None,
                speakers: 1
            })
        );
        assert!(!format!("{notice:?}").contains("secret"));
        let literal = meeting_with(Some("Untitled meeting"), &[unnamed]);
        let named = ready_notification(&literal, Path::new("data"), Path::new("library"), true);
        assert_eq!(named.body, notice.body);
        assert_eq!(
            named.notice,
            Some(NoticeKind::FinalTranscript {
                title: literal.title,
                speakers: 1
            })
        );
    }

    /// A merged group is one speaker in the meeting: it counts once, by its
    /// kept speaker's name, and is dismissed only while all of it is.
    #[test]
    fn final_transcript_notification_counts_a_merged_group_once() {
        let grouped = |speakers: &[fn(&mut schema::Speaker)]| {
            let mut meeting = meeting_with(Some("Weekly sync"), speakers);
            // S1 and S2 are shown as S1.
            meeting.speaker_groups.push(schema::SpeakerGroup::new(
                sid(1),
                [sid(2)],
                schema::GroupOrigin::User,
            ));
            ready_notification(&meeting, Path::new("data"), Path::new("library"), true).body
        };
        assert_eq!(
            grouped(&[unnamed, unnamed, unnamed]),
            "2 speakers in “Weekly sync” need a name."
        );
        // The kept speaker's name is the group's.
        assert_eq!(
            grouped(&[confirmed, unnamed, confirmed]),
            "No speakers left to review in “Weekly sync”."
        );
        // One undismissed member keeps the group in review.
        assert_eq!(
            grouped(&[dismissed, unnamed, confirmed]),
            "1 speaker in “Weekly sync” needs a name."
        );
        assert_eq!(
            grouped(&[dismissed, dismissed, confirmed]),
            "No speakers left to review in “Weekly sync”."
        );
    }

    #[tokio::test]
    async fn an_unreadable_unrelated_meeting_never_hides_the_saved_one() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path());
        let (_, meeting) = saved_recording(&daemon, "readable");
        // Sorted before the saved meeting, so the scan meets it first.
        let broken = daemon
            .shared
            .lib
            .root()
            .join("2001")
            .join("01")
            .join("broken-0000aa");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(
            broken.join(broscribe_core::paths::MEETING_JSON),
            b"{ not a meeting",
        )
        .unwrap();
        let saved = saved_meeting(&daemon.shared, "readable").unwrap();
        assert_eq!(saved.id, meeting.id);
        assert!(saved_meeting(&daemon.shared, "never-saved").is_none());
    }

    #[tokio::test]
    async fn crashed_worker_counts_one_attempt_whether_or_not_it_claimed() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path());
        let lib = &daemon.shared.lib;
        let queue = Queue::open(lib.root()).unwrap();
        // A child process that dies: its PID is not alive for the daemon.
        let child = FakeProcessProbe::new(4242);
        for case in ["before_claim", "holding_lease", "after_release"] {
            let id = lib
                .write(|tx| queue.enqueue(tx, "synthetic", case, serde_json::json!({})))
                .unwrap();
            let old = queue.get(&id).unwrap();
            match case {
                "holding_lease" => {
                    // Dropping the handle stops the heartbeat but keeps the
                    // lease, as a crash would.
                    drop(queue.claim(lib, &id, &child).unwrap().unwrap());
                }
                "after_release" => {
                    let lease = queue.claim(lib, &id, &child).unwrap().unwrap();
                    lease
                        .commit(lib, JobState::Analyzed, |_, _| Ok(()))
                        .unwrap();
                    lease.release(lib).unwrap();
                }
                _ => {}
            }
            assert_eq!(
                reconcile(&daemon.shared, &old, false).unwrap(),
                Reconciled::Failed
            );
            let job = queue.get(&id).unwrap();
            assert_eq!(
                (job.state, job.attempts, job.lease.is_none()),
                (JobState::Failed, 1, true),
                "{case}"
            );
        }
    }

    /// Fable low 2: a run whose job failed for good and was restarted in
    /// the same process (an automatic deletion) exits with failure; the
    /// restarted job spends no attempt and is not called a crash.
    #[tokio::test]
    async fn r78_a_job_restarted_by_its_own_run_is_no_crash() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path());
        let lib = &daemon.shared.lib;
        let queue = Queue::open(lib.root()).unwrap();
        let id = lib
            .write(|tx| queue.enqueue(tx, "synthetic", "restarted", serde_json::json!({})))
            .unwrap();
        let old = queue.get(&id).unwrap();
        let child = FakeProcessProbe::new(4242);
        let lease = queue.claim(lib, &id, &child).unwrap().unwrap();
        lease.fail(lib, "synthetic failure").unwrap();
        lease.release(lib).unwrap();
        lib.write(|tx| queue.enqueue(tx, "synthetic", "restarted", serde_json::json!({})))
            .unwrap();
        assert_eq!(
            reconcile(&daemon.shared, &old, false).unwrap(),
            Reconciled::Waiting
        );
        let job = queue.get(&id).unwrap();
        assert_eq!(
            (job.state, job.attempts, job.error),
            (JobState::Queued, 0, None)
        );
    }

    #[tokio::test]
    async fn a_worker_stopped_by_shutdown_spends_no_attempt() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon_with(
            tmp.path(),
            script_worker(
                tmp.path(),
                r#"echo '{"event":"progress","message":"'$$'"}'; exec sleep 30"#,
                r#"Write-Output ('{"event":"progress","message":"' + $PID + '"}'); Start-Sleep -Seconds 30"#,
            ),
        );
        let lib = &daemon.shared.lib;
        let queue = Queue::open(lib.root()).unwrap();
        let job = enqueue_voice(&daemon.shared, "m-0000a1", "stopped-run");
        let next = enqueue_voice(&daemon.shared, "m-0000a1", "next");
        let (id, next_id) = (job.id.clone(), next.id.clone());
        let events = daemon.subscribe();
        let mut starting = daemon.subscribe();
        // Shut down when the worker just took the second job, before the
        // agent heard of it.
        let stop = async {
            while let Some(event) = starting.next().await {
                if let Event::JobProgress(p) = event
                    && let Some(pid) = p.message
                {
                    let worker = FakeProcessProbe::new(pid.parse().unwrap());
                    drop(queue.claim(lib, &next_id, &worker).unwrap().unwrap());
                    daemon.trigger_shutdown();
                    return;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(run_job(&daemon.shared, job, vec![next], false), stop)
        })
        .await
        .unwrap();
        for id in [&id, &next_id] {
            let after = queue.get(id).unwrap();
            assert_eq!(
                (after.state, after.attempts, after.lease, after.error),
                (JobState::Queued, 0, None, None)
            );
        }
        assert_eq!(
            progress_of(&events, &id).last().map(|p| p.0.as_str()),
            Some("waiting")
        );
    }

    #[tokio::test]
    async fn a_claim_of_a_worker_stopped_by_shutdown_is_released_without_an_attempt() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path());
        let lib = &daemon.shared.lib;
        let queue = Queue::open(lib.root()).unwrap();
        let id = lib
            .write(|tx| queue.enqueue(tx, "synthetic", "stopped-claim", serde_json::json!({})))
            .unwrap();
        // The child claimed the job, then was stopped and reaped: its lease
        // stays behind, as the agent's kill leaves it.
        let child = FakeProcessProbe::new(4243);
        let lease = queue.claim(lib, &id, &child).unwrap().unwrap();
        let token = holder_token(&daemon.shared, &id, 4243).unwrap();
        assert_eq!(token, lease.token());
        drop(lease);
        assert_eq!(
            release_stopped(&daemon.shared, &id, Some(4243), Some(&token)).unwrap(),
            Reconciled::Waiting
        );
        let job = queue.get(&id).unwrap();
        assert_eq!(
            (job.state, job.attempts, job.lease.is_none()),
            (JobState::Queued, 0, true)
        );
        // The next start's claim takes no crashed lease over: still none spent.
        let next_run = queue
            .claim(lib, &id, daemon.shared.probe.as_ref())
            .unwrap()
            .unwrap();
        assert_eq!(next_run.claimed_job().attempts, 0);
    }

    #[tokio::test]
    async fn a_job_keeping_the_users_only_copy_is_never_scheduled() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path());
        let lib = &daemon.shared.lib;
        let queue = Queue::open(lib.root()).unwrap();
        let id = lib
            .write(|tx| queue.enqueue(tx, "import", "conflicted", serde_json::json!({})))
            .unwrap();
        let kept = queue.job_dir(&id).join("audio.wav");
        std::fs::write(&kept, b"synthetic").unwrap();
        let lease = queue
            .claim(lib, &id, daemon.shared.probe.as_ref())
            .unwrap()
            .unwrap();
        lease.fail_keeping(lib, "kept", kept.clone()).unwrap();
        lease.release(lib).unwrap();
        // Even reset to queued by hand, it stays out of the schedule.
        lib.write(|tx| queue.set_state(tx, &id, JobState::Queued, None))
            .unwrap();
        assert!(next(&daemon.shared).unwrap().job.is_none());
        assert!(pending(&daemon.shared).unwrap().is_empty());
        assert!(kept.is_file());
    }

    #[tokio::test]
    async fn a_corrupt_job_record_never_blocks_a_healthy_job() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path());
        let lib = &daemon.shared.lib;
        let queue = Queue::open(lib.root()).unwrap();
        let corrupt = JobId::for_key("synthetic", "corrupt-record");
        std::fs::create_dir_all(queue.job_dir(&corrupt)).unwrap();
        std::fs::write(
            queue
                .job_dir(&corrupt)
                .join(broscribe_core::queue::JOB_JSON),
            b"{ not a job",
        )
        .unwrap();
        let healthy = lib
            .write(|tx| queue.enqueue(tx, "synthetic", "healthy", serde_json::json!({})))
            .unwrap();
        let scan = next(&daemon.shared).unwrap();
        assert_eq!(scan.job.map(|j| j.id), Some(healthy.clone()));
        assert_eq!(scan.waiting, 1);
        assert_eq!(pending(&daemon.shared).unwrap(), vec![healthy]);
    }

    #[tokio::test]
    async fn a_job_the_worker_left_waiting_spends_no_attempt_and_is_not_rerun_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path());
        let lib = &daemon.shared.lib;
        let queue = Queue::open(lib.root()).unwrap();
        // A manifest entry whose import is still running, or an analyzed
        // entry waiting for its batch: the worker leaves it as it was.
        for state in [JobState::Queued, JobState::Analyzed] {
            let id = lib
                .write(|tx| {
                    let id = queue.enqueue(
                        tx,
                        "manifest",
                        &format!("{state:?}"),
                        serde_json::json!({}),
                    )?;
                    queue.set_state(tx, &id, state, None)?;
                    Ok(id)
                })
                .unwrap();
            let old = queue.get(&id).unwrap();
            assert_eq!(next(&daemon.shared).unwrap().job.unwrap().id, id);
            assert_eq!(
                reconcile(&daemon.shared, &old, true).unwrap(),
                Reconciled::Waiting
            );
            let job = queue.get(&id).unwrap();
            assert_eq!((job.state, job.attempts), (state, 0), "{state:?}");
            // Held back until its wait ends, and the scheduler sleeps no
            // longer than that.
            let scan = next(&daemon.shared).unwrap();
            assert!(scan.job.is_none(), "{state:?}");
            assert_eq!(scan.deferred, 1, "{state:?}");
            assert!(
                scan.wake_in
                    .is_some_and(|w| w <= daemon.shared.cfg.retry_backoff),
                "{state:?}"
            );
            lib.write(|tx| queue.set_state(tx, &id, JobState::Done, None))
                .unwrap();
        }
    }

    #[tokio::test]
    async fn manifest_sibling_failure_never_charges_selected_deferred_job_or_hijacks_its_events() {
        use broscribe_core::queue::MANIFEST_KIND;

        // 1. Selected deferred job J (`Analyzed, 0`) alongside a discovered
        // manifest sibling F that emits an accounting `(io)` failure while
        // `broscribe-worker` exits 0 (`requested_failed == 0`).
        let tmp = tempfile::tempdir().unwrap();
        let seed_lib = broscribe_core::Library::open(tmp.path().join("library")).unwrap();
        let seed_queue = Queue::open(seed_lib.root()).unwrap();
        let (job_j, job_f) = seed_lib
            .write(|tx| {
                let j =
                    seed_queue.enqueue(tx, MANIFEST_KIND, "deferred-j", serde_json::json!({}))?;
                seed_queue.set_state(tx, &j, JobState::Analyzed, None)?;
                let f =
                    seed_queue.enqueue(tx, MANIFEST_KIND, "sibling-f", serde_json::json!({}))?;
                seed_queue.set_state(tx, &f, JobState::Analyzed, None)?;
                Ok((j, f))
            })
            .unwrap();
        // Simulate sibling F having advanced once (attempts == 2) on disk.
        let child = FakeProcessProbe::new(4242);
        for _ in 0..2 {
            let lease = seed_queue
                .claim(&seed_lib, &job_f, &child)
                .unwrap()
                .unwrap();
            lease
                .fail(
                    &seed_lib,
                    "meeting m-1 still has speaker centroids of old: no speech",
                )
                .unwrap();
            lease.release(&seed_lib).unwrap();
        }
        let f_attempt = seed_queue.get(&job_f).unwrap().failure_attempt().unwrap();

        let lines = [
            serde_json::json!({"event":"job_started","job_id":job_j.as_str(),"kind":MANIFEST_KIND}),
            serde_json::json!({"event":"job_started","job_id":job_f.as_str(),"kind":MANIFEST_KIND}),
            serde_json::json!({"event":"job_done","job_id":job_j.as_str(),"kind":MANIFEST_KIND,"message":"left to another process"}),
            serde_json::json!({
                "event":"job_failed",
                "job_id":job_f.as_str(),
                "kind":MANIFEST_KIND,
                "failure_attempt":f_attempt,
                "message":"could not record the unavailable re-embedding attempt: dir_sync failed (io)"
            }),
        ];
        let sh = lines
            .iter()
            .map(|l| format!("printf '%s\\n' '{l}'"))
            .collect::<Vec<_>>()
            .join("\n");
        let ps = lines
            .iter()
            .map(|l| format!("Write-Output '{l}'"))
            .collect::<Vec<_>>()
            .join("; ");

        let daemon = daemon_with(tmp.path(), script_worker(tmp.path(), &sh, &ps));
        let queue = Queue::open(daemon.shared.lib.root()).unwrap();
        let selected_j = queue.get(&job_j).unwrap();
        let events = daemon.subscribe();

        assert!(
            tokio::time::timeout(
                Duration::from_secs(20),
                run_job(&daemon.shared, selected_j, Vec::new(), false),
            )
            .await
            .unwrap()
        );

        let after_j = queue.get(&job_j).unwrap();
        assert_eq!(
            (after_j.state, after_j.attempts, after_j.error.as_deref()),
            (JobState::Analyzed, 0, None),
            "selected deferred J must stay Analyzed with 0 attempts"
        );
        let after_f = queue.get(&job_f).unwrap();
        assert_eq!((after_f.state, after_f.attempts), (JobState::Failed, 2));

        let all_events: Vec<JobProgress> = std::iter::from_fn(|| events.try_next())
            .filter_map(|e| match e {
                Event::JobProgress(p) => Some(p),
                _ => None,
            })
            .collect();
        let j_events: Vec<&JobProgress> = all_events
            .iter()
            .filter(|p| p.job_id == job_j.as_str())
            .collect();
        assert!(
            j_events.iter().all(|p| p.phase != "failed"
                && p.phase != "crashed"
                && !p
                    .message
                    .as_deref()
                    .is_some_and(|m| m.contains("(io)") || m.contains("re-embedding"))),
            "sibling F's failure must never be attributed to J: {j_events:?}"
        );
        assert_eq!(
            j_events
                .last()
                .map(|p| (p.phase.as_str(), p.message.as_deref())),
            Some(("waiting", Some("left to another process")))
        );
        let f_failed = all_events
            .iter()
            .find(|p| p.job_id == job_f.as_str() && p.phase == "failed")
            .expect("sibling F's failure event must still be published under F's ID");
        assert_eq!(f_failed.kind, MANIFEST_KIND);
        assert!(
            f_failed
                .message
                .as_deref()
                .is_some_and(|m| m.contains("(io)")),
            "expected (io) error on F: {f_failed:?}"
        );
        assert_eq!(
            f_failed.failure_attempt.as_deref(),
            Some(f_attempt.as_str())
        );

        // 2. Selected deferred job J already at `Failed, 2` with its actionable
        // error alongside an ordinary unavailable sibling F failing: exit 0
        // keeps J at `Failed, 2` with its original error intact.
        let tmp2 = tempfile::tempdir().unwrap();
        let seed_lib2 = broscribe_core::Library::open(tmp2.path().join("library")).unwrap();
        let seed_queue2 = Queue::open(seed_lib2.root()).unwrap();
        let (job_j2, job_f2) = seed_lib2
            .write(|tx| {
                let j = seed_queue2.enqueue(
                    tx,
                    MANIFEST_KIND,
                    "deferred-failed-j",
                    serde_json::json!({}),
                )?;
                let f =
                    seed_queue2.enqueue(tx, MANIFEST_KIND, "unavail-f", serde_json::json!({}))?;
                Ok((j, f))
            })
            .unwrap();
        let orig_err = "meeting m-2 still has speaker centroids of old: no usable speech";
        for _ in 0..2 {
            let lease = seed_queue2
                .claim(&seed_lib2, &job_j2, &child)
                .unwrap()
                .unwrap();
            lease.fail(&seed_lib2, orig_err).unwrap();
            lease.release(&seed_lib2).unwrap();
        }
        let lease_f2 = seed_queue2
            .claim(&seed_lib2, &job_f2, &child)
            .unwrap()
            .unwrap();
        lease_f2
            .fail(&seed_lib2, "meeting m-3 recording file is missing")
            .unwrap();
        lease_f2.release(&seed_lib2).unwrap();

        let lines2 = [
            serde_json::json!({"event":"job_started","job_id":job_j2.as_str(),"kind":MANIFEST_KIND}),
            serde_json::json!({"event":"job_started","job_id":job_f2.as_str(),"kind":MANIFEST_KIND}),
            serde_json::json!({"event":"job_done","job_id":job_j2.as_str(),"kind":MANIFEST_KIND,"message":"left to another process"}),
            serde_json::json!({
                "event":"job_failed",
                "job_id":job_f2.as_str(),
                "kind":MANIFEST_KIND,
                "message":"meeting m-3 recording file is missing (internal)"
            }),
        ];
        let sh2 = lines2
            .iter()
            .map(|l| format!("printf '%s\\n' '{l}'"))
            .collect::<Vec<_>>()
            .join("\n");
        let ps2 = lines2
            .iter()
            .map(|l| format!("Write-Output '{l}'"))
            .collect::<Vec<_>>()
            .join("; ");

        let daemon2 = daemon_with(tmp2.path(), script_worker(tmp2.path(), &sh2, &ps2));
        let queue2 = Queue::open(daemon2.shared.lib.root()).unwrap();
        let selected_j2 = queue2.get(&job_j2).unwrap();
        let events2 = daemon2.subscribe();

        assert!(
            tokio::time::timeout(
                Duration::from_secs(20),
                run_job(&daemon2.shared, selected_j2, Vec::new(), false),
            )
            .await
            .unwrap()
        );

        let after_j2 = queue2.get(&job_j2).unwrap();
        assert_eq!(
            (after_j2.state, after_j2.attempts, after_j2.error.as_deref()),
            (JobState::Failed, 2, Some(orig_err)),
            "deferred Failed,2 job J must keep its attempts and actionable error"
        );
        let j2_phases: Vec<_> = progress_of(&events2, &job_j2);
        assert!(
            j2_phases.iter().all(|(p, _, m)| p != "failed"
                && p != "crashed"
                && !m.as_deref().is_some_and(|s| s.contains("m-3"))),
            "sibling F's error leaked into J2: {j2_phases:?}"
        );

        // 3. A completed manifest job whose folder cleanup removed reconciles
        // as Done on clean worker exit (0).
        let removed_j = daemon2
            .shared
            .lib
            .write(|tx| queue2.enqueue(tx, MANIFEST_KIND, "cleaned-up-j", serde_json::json!({})))
            .unwrap();
        let snapshot_j = queue2.get(&removed_j).unwrap();
        std::fs::remove_dir_all(queue2.job_dir(&removed_j)).unwrap();
        assert_eq!(
            reconcile(&daemon2.shared, &snapshot_j, true).unwrap(),
            Reconciled::Done
        );
    }

    #[tokio::test]
    async fn a_prepared_move_is_scheduled_only_for_recovery_with_or_without_other_jobs() {
        use broscribe_core::queue::{IMPORT_OTHER_AUDIO_KIND, MOVE_JOURNAL, MOVE_RECOVERY_RETRY};
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path());
        let s = &daemon.shared;
        let queue = Queue::open(s.lib.root()).unwrap();
        let earlier = s
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    "earlier",
                    serde_json::json!({
                        "session_id": "earlier",
                        "journal_dir": s.cfg.journal_root().join("earlier"),
                    }),
                )
            })
            .unwrap();
        let readonly = || {
            let snap = own_jobs(s, &queue).unwrap();
            let (classifier, wake) = StoppedJobClassifier::new_readonly_with_wake(s, &queue, &snap);
            (
                classifier.classify(&queue.get(&earlier).unwrap()).unwrap(),
                wake,
            )
        };
        let id = s
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    IMPORT_OTHER_AUDIO_KIND,
                    "sha",
                    serde_json::json!({"prepared": true, "interactive": true}),
                )
            })
            .unwrap();
        let child = FakeProcessProbe::new(4242);
        drop(queue.claim(&s.lib, &id, &child).unwrap().unwrap());
        // A prepared Copy has no journal. It fails once and cannot cause
        // another worker launch, even with no other jobs in the queue.
        let scan = next(s).unwrap();
        assert_eq!(scan.job.unwrap().id, earlier);
        assert!(!scan.recover_moves);
        assert_eq!(queue.get(&id).unwrap().state, JobState::Failed);
        assert_eq!(pending(s).unwrap(), std::slice::from_ref(&earlier));

        std::fs::write(queue.job_dir(&id).join(MOVE_JOURNAL), "{}").unwrap();

        let scan = next(s).unwrap();
        assert!(scan.recover_moves);
        assert_eq!(scan.job.unwrap().id, id);
        assert_eq!(
            scan.stopped["earlier"],
            StoppedRecordingState::Queued { ahead: 1 }
        );
        assert_eq!(readonly().0, scan.stopped["earlier"]);
        assert_eq!(queue.get(&id).unwrap().state, JobState::Failed);
        let lease = queue
            .claim_due_move_recovery(&s.lib, &id, s.probe.as_ref())
            .unwrap()
            .unwrap();
        lease
            .defer_move_recovery(&s.lib, "synthetic backoff")
            .unwrap();
        lease.release(&s.lib).unwrap();

        let scan = next(s).unwrap();
        assert!(!scan.recover_moves);
        assert_eq!(scan.job.unwrap().id, earlier);
        assert_eq!(
            scan.stopped["earlier"],
            StoppedRecordingState::Queued { ahead: 0 }
        );
        let (state, wake) = readonly();
        assert_eq!(state, scan.stopped["earlier"]);
        assert!(wake.is_some_and(|delay| !delay.is_zero() && delay <= MOVE_RECOVERY_RETRY));
        assert!(
            scan.wake_in
                .is_some_and(|delay| !delay.is_zero() && delay <= MOVE_RECOVERY_RETRY)
        );
        s.lib
            .write(|tx| queue.set_state(tx, &earlier, JobState::Done, None))
            .unwrap();
        assert!(next(s).unwrap().job.is_none());
        let mut job = queue.get(&id).unwrap();
        job.not_before = None;
        broscribe_core::fsutil::write_json_atomic(
            &queue.job_dir(&id).join(broscribe_core::queue::JOB_JSON),
            &job,
        )
        .unwrap();
        assert_eq!(pending(s).unwrap(), std::slice::from_ref(&id));
        let scan = next(s).unwrap();
        assert!(scan.recover_moves);
        assert_eq!(scan.job.unwrap().id, id);
        std::fs::remove_file(queue.job_dir(&id).join(MOVE_JOURNAL)).unwrap();
        // An older rollback may have left a future deadline despite
        // removing the journal. Nothing is waiting, even before it elapses.
        job.not_before = Some(schema::now() + chrono::TimeDelta::minutes(15));
        broscribe_core::fsutil::write_json_atomic(
            &queue.job_dir(&id).join(broscribe_core::queue::JOB_JSON),
            &job,
        )
        .unwrap();
        assert_eq!(reconcile(s, &job, true).unwrap(), Reconciled::Failed);
        let scan = next(s).unwrap();
        assert_eq!(scan.deferred, 0);
        assert!(scan.job.is_none() && scan.wake_in.is_none());
        assert!(pending(s).unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_interrupted_interactive_job_never_starves_later_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path());
        let lib = &daemon.shared.lib;
        let queue = Queue::open(lib.root()).unwrap();
        let meeting = broscribe_core::MeetingId::parse("m-0000e1").unwrap();
        let interrupted = lib
            .write(|tx| {
                queue.restart_finished(
                    tx,
                    broscribe_core::queue::ENRICH_KIND,
                    meeting.as_str(),
                    serde_json::json!({"meeting_id": meeting, "interactive": true}),
                )
            })
            .unwrap();
        // The terminal's run was interrupted: one failure, attempts left.
        let lease = queue
            .claim(lib, &interrupted, daemon.shared.probe.as_ref())
            .unwrap()
            .unwrap();
        lease.fail(lib, "interrupted").unwrap();
        lease.release(lib).unwrap();
        let job = queue.get(&interrupted).unwrap();
        assert!(job.state == JobState::Failed && job.attempts < daemon.shared.cfg.max_attempts);
        let later = lib
            .write(|tx| queue.enqueue(tx, "synthetic", "later", serde_json::json!({})))
            .unwrap();
        assert_eq!(next(&daemon.shared).unwrap().job.unwrap().id, later);
        assert_eq!(
            pending(&daemon.shared).unwrap(),
            std::slice::from_ref(&later)
        );
        lib.write(|tx| queue.set_state(tx, &later, JobState::Done, None))
            .unwrap();
        assert!(next(&daemon.shared).unwrap().job.is_none());
    }

    #[tokio::test]
    async fn final_jobs_map_to_retrying_while_attempts_remain_and_failed_after() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path());
        let lib = &daemon.shared.lib;
        let probe = daemon.shared.probe.as_ref();
        let queue = Queue::open(lib.root()).unwrap();
        let enqueue_final = |session: &str, mut input: serde_json::Value| {
            input["journal_dir"] =
                serde_json::json!(daemon.shared.cfg.journal_root().join(session));
            lib.write(|tx| queue.enqueue(tx, RECORD_FINAL_KIND, session, input))
                .unwrap()
        };
        let fail_once = |id: &JobId| {
            let lease = queue.claim(lib, id, probe).unwrap().unwrap();
            lease.fail(lib, "synthetic failure").unwrap();
            lease.release(lib).unwrap();
        };
        let retrying = enqueue_final("retrying", serde_json::json!({"session_id": "retrying"}));
        fail_once(&retrying);
        let spent = enqueue_final("spent", serde_json::json!({"session_id": "spent"}));
        for _ in 0..daemon.shared.cfg.max_attempts {
            fail_once(&spent);
        }
        // An interactive run is never retried automatically.
        let interactive = enqueue_final(
            "interactive",
            serde_json::json!({"session_id": "interactive", "interactive": true}),
        );
        fail_once(&interactive);

        let scan = next(&daemon.shared).unwrap();
        let failed = StoppedRecordingState::Failed {
            error: Some("synthetic failure".into()),
        };
        assert_eq!(scan.stopped["spent"], failed);
        assert_eq!(scan.stopped["interactive"], failed);
        let backoff = daemon.shared.cfg.retry_backoff.as_secs();
        assert!(
            matches!(
                &scan.stopped["retrying"],
                StoppedRecordingState::Retrying { attempts: 1, retry_in_s, error: Some(e) }
                    if (1..=backoff).contains(retry_in_s) && e == "synthetic failure"
            ),
            "{:?}",
            scan.stopped["retrying"]
        );
        // Nothing runs before the backoff ends; the scheduler wakes for it.
        assert!(scan.job.is_none());
        assert_eq!((scan.waiting, scan.deferred), (0, 1));
        assert!(
            scan.wake_in
                .is_some_and(|w| w <= daemon.shared.cfg.retry_backoff)
        );
    }

    #[tokio::test]
    async fn queued_final_jobs_report_how_many_run_first() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path());
        let lib = &daemon.shared.lib;
        let queue = Queue::open(lib.root()).unwrap();
        let first = lib
            .write(|tx| queue.enqueue(tx, "synthetic", "ahead-of-finals", serde_json::json!({})))
            .unwrap();
        for session in ["queued-a", "queued-b"] {
            // Distinct creation times keep the scheduler order certain.
            std::thread::sleep(Duration::from_millis(5));
            lib.write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    serde_json::json!({
                        "session_id": session,
                        "journal_dir": daemon.shared.cfg.journal_root().join(session),
                    }),
                )
            })
            .unwrap();
        }
        let scan = next(&daemon.shared).unwrap();
        assert_eq!(scan.job.map(|j| j.id), Some(first));
        assert_eq!(scan.waiting, 3);
        assert_eq!(
            scan.stopped["queued-a"],
            StoppedRecordingState::Queued { ahead: 1 }
        );
        assert_eq!(
            scan.stopped["queued-b"],
            StoppedRecordingState::Queued { ahead: 2 }
        );
    }

    #[tokio::test]
    async fn worker_lines_become_progress_and_keep_their_message() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon_with(
            tmp.path(),
            script_worker(
                tmp.path(),
                r#"printf '%s\n' '{"event":"job_started"}' '{"event":"progress","fraction":0.5,"message":"2 of 4 meetings checked"}' '{"event":"idle"}' 'not a worker line'"#,
                r#"Write-Output '{"event":"job_started"}'; Write-Output '{"event":"progress","fraction":0.5,"message":"2 of 4 meetings checked"}'; Write-Output '{"event":"idle"}'; Write-Output 'not a worker line'"#,
            ),
        );
        let lib = &daemon.shared.lib;
        let queue = Queue::open(lib.root()).unwrap();
        let id = lib
            .write(|tx| queue.enqueue(tx, "synthetic", "worker-lines", serde_json::json!({})))
            .unwrap();
        let job = queue.get(&id).unwrap();
        let events = daemon.subscribe();
        tokio::time::timeout(
            Duration::from_secs(10),
            run_job(&daemon.shared, job, Vec::new(), false),
        )
        .await
        .unwrap();
        let message = Some("2 of 4 meetings checked".to_owned());
        assert_eq!(
            progress_of(&events, &id),
            vec![
                ("started".to_owned(), None, None),
                ("started".to_owned(), None, None),
                ("progress".to_owned(), Some(0.5), message.clone()),
                // Exited without completing: left waiting, no attempt.
                ("waiting".to_owned(), None, message),
            ]
        );
        assert_eq!(queue.get(&id).unwrap().attempts, 0);
    }

    fn enqueue_voice(s: &Shared, meeting: &str, key: &str) -> Job {
        let queue = Queue::open(s.lib.root()).unwrap();
        let input = serde_json::json!({ "meeting_id": meeting, "model": "synthetic" });
        let id = s
            .lib
            .write(|tx| queue.enqueue(tx, CONFIRM_KIND, key, input))
            .unwrap();
        queue.get(&id).unwrap()
    }

    #[tokio::test]
    async fn a_batch_takes_only_the_voices_right_behind_the_first() {
        let tmp = tempfile::tempdir().unwrap();
        let daemon = daemon(tmp.path());
        let s = &daemon.shared;
        let queue = Queue::open(s.lib.root()).unwrap();
        let first = enqueue_voice(s, "m-0000a1", "first");
        let second = enqueue_voice(s, "m-0000a1", "second");
        let summary = s
            .lib
            .write(|tx| queue.enqueue(tx, "enrich", "summary", serde_json::json!({})))
            .unwrap();
        let later = enqueue_voice(s, "m-0000a1", "later");
        enqueue_voice(s, "m-0000b2", "another meeting");
        let chosen = || {
            let scan = next(s).unwrap();
            let batch: Vec<_> = scan.batch.into_iter().map(|job| job.id).collect();
            (scan.job.unwrap().id, batch)
        };
        assert_eq!(chosen(), (first.id.clone(), vec![second.id.clone()]));
        for done in [first.id, second.id] {
            s.lib
                .write(|tx| queue.set_state(tx, &done, JobState::Done, None))
                .unwrap();
        }
        assert_eq!(chosen(), (summary.clone(), vec![]));
        s.lib
            .write(|tx| queue.set_state(tx, &summary, JobState::Done, None))
            .unwrap();
        assert_eq!(chosen(), (later.id, vec![]));
    }

    #[tokio::test]
    async fn a_recording_ends_a_batch_while_the_queue_is_ranked() {
        let tmp = tempfile::tempdir().unwrap();
        let line = |text| format!(r#"{{"event":"progress","message":"{text}"}}"#);
        let (up, closed) = (line("up"), line("closed"));
        let daemon = daemon_with(
            tmp.path(),
            script_worker(
                tmp.path(),
                &format!("echo '{up}'; cat > /dev/null; echo '{closed}'"),
                &format!(
                    "Write-Output '{up}'; [Console]::In.ReadToEnd() | Out-Null; \
                     Write-Output '{closed}'"
                ),
            ),
        );
        let s = &daemon.shared;
        let [job, next] = ["first", "second"].map(|key| enqueue_voice(s, "m-0000a1", key));
        let mut events = daemon.subscribe();
        let mut said = async |text: &str| {
            while let Some(event) = events.next().await {
                if matches!(event, Event::JobProgress(p) if p.message.as_deref() == Some(text)) {
                    return;
                }
            }
        };
        let record = async {
            said("up").await;
            // A ranking that has begun stops at this lock.
            let (locked, is_locked) = std::sync::mpsc::channel();
            let (unlock, may_unlock) = std::sync::mpsc::channel::<()>();
            let shared = s.clone();
            let holder = std::thread::spawn(move || {
                let _waiting = lock(&shared.waiting);
                locked.send(()).unwrap();
                let _ = may_unlock.recv();
            });
            is_locked.recv().unwrap();
            let rankings = s.rerank_gen.load(Ordering::Acquire);
            s.rank_wake.notify_one();
            while s.rerank_gen.load(Ordering::Acquire) == rankings {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            s.test_recording().store(true, Ordering::Release);
            s.rank_wake.notify_one();
            said("closed").await;
            drop(unlock);
            holder.join().unwrap();
        };
        tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(run_job(s, job, vec![next], false), record)
        })
        .await
        .expect("the worker hears of the recording before the ranking ends");
    }

    #[tokio::test]
    async fn a_crash_in_a_batch_is_charged_to_the_job_that_ran() {
        let tmp = tempfile::tempdir().unwrap();
        let [first, second] = ["first", "second"].map(|key| JobId::for_key(CONFIRM_KIND, key));
        let done = format!(r#"{{"event":"job_done","job_id":"{first}","message":"one"}}"#);
        let started = |id| format!(r#"{{"event":"job_started","job_id":"{id}"}}"#);
        let daemon = daemon_with(
            tmp.path(),
            script_worker(
                tmp.path(),
                // An older worker takes one job ID and no further argument.
                &format!(
                    "echo '{done}'; echo '{}'; [ $# -ne 4 ] || exit 1",
                    started("'$BROSCRIBE_BATCH_JOBS'")
                ),
                &format!(
                    "Write-Output '{done}'; Write-Output '{}'; exit 1",
                    started(second.as_str())
                ),
            ),
        );
        let s = &daemon.shared;
        let events = daemon.subscribe();
        let jobs = ["first", "second"].map(|key| enqueue_voice(s, "m-0000a1", key));
        let [job, next] = jobs;
        tokio::time::timeout(Duration::from_secs(20), run_job(s, job, vec![next], false))
            .await
            .unwrap();
        let queue = Queue::open(s.lib.root()).unwrap();
        let attempts = |id| queue.get(id).unwrap().attempts;
        assert_eq!((attempts(&first), attempts(&second)), (0, 1));
        assert_eq!(
            progress_of(&events, &second),
            [
                ("started".into(), None, None),
                ("crashed".into(), None, None)
            ]
        );
    }

    #[tokio::test]
    async fn waiting_backoffs_are_scoped_per_daemon_and_pruned_when_expired() {
        let tmp_a = tempfile::tempdir().unwrap();
        let tmp_b = tempfile::tempdir().unwrap();
        let daemon_a = daemon(tmp_a.path());
        let daemon_b = daemon(tmp_b.path());
        let queue_a = Queue::open(daemon_a.shared.lib.root()).unwrap();
        let queue_b = Queue::open(daemon_b.shared.lib.root()).unwrap();
        let id_a = daemon_a
            .shared
            .lib
            .write(|tx| queue_a.enqueue(tx, "synthetic", "same-key", serde_json::json!({})))
            .unwrap();
        let id_b = daemon_b
            .shared
            .lib
            .write(|tx| queue_b.enqueue(tx, "synthetic", "same-key", serde_json::json!({})))
            .unwrap();
        assert_eq!(id_a, id_b);

        let stale_id = JobId::for_key("synthetic", "deleted-job");
        {
            let mut waiting = lock(&daemon_a.shared.waiting);
            waiting.insert(id_a.clone(), Instant::now() + Duration::from_secs(60));
            waiting.insert(stale_id.clone(), Instant::now() - Duration::from_secs(1));
        }

        let scan_a = next(&daemon_a.shared).unwrap();
        assert_eq!((scan_a.waiting, scan_a.deferred), (0, 1));
        assert!(scan_a.job.is_none());
        assert!(!lock(&daemon_a.shared.waiting).contains_key(&stale_id));

        let scan_b = next(&daemon_b.shared).unwrap();
        assert_eq!(scan_b.job.map(|j| j.id), Some(id_b));
        assert_eq!((scan_b.waiting, scan_b.deferred), (1, 0));
    }

    #[tokio::test]
    async fn p3a_rerank_queued_stopped_respects_rerank_gen_retry_gen_and_revoked() {
        let tmp = tempfile::tempdir().unwrap();
        let d = daemon(tmp.path());
        let queue = Queue::open(d.shared.lib.root()).unwrap();
        let s1 = "s-rerank-1";
        let s2 = "s-rerank-2";
        let s_revoked = "s-revoked";
        let jroot = d.shared.cfg.journal_root();
        let j1 = d
            .shared
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    s1,
                    serde_json::json!({ "session_id": s1, "journal_dir": jroot.join(s1) }),
                )
            })
            .unwrap();
        let _j2 = d
            .shared
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    s2,
                    serde_json::json!({ "session_id": s2, "journal_dir": jroot.join(s2) }),
                )
            })
            .unwrap();
        let j_rev = d
            .shared
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    s_revoked,
                    serde_json::json!({ "session_id": s_revoked, "journal_dir": jroot.join(s_revoked) }),
                )
            })
            .unwrap();
        // Mark s_revoked as REVOKED (terminal finished).
        let probe = d.shared.probe.as_ref();
        let lease = queue.claim(&d.shared.lib, &j_rev, probe).unwrap().unwrap();
        lease
            .fail_terminal(&d.shared.lib, broscribe_core::queue::REVOKED)
            .unwrap();
        lease.release(&d.shared.lib).unwrap();

        // Populate s.stopped with s1 (Queued), s2 (Queued), and s_revoked (Queued).
        {
            let mut store = lock(d.shared.test_stopped());
            for sid in [s1, s2, s_revoked] {
                store.entries.push(broscribe_ipc::StoppedRecording {
                    session_id: sid.into(),
                    title: None,
                    tags: Vec::new(),
                    stopped_at: chrono::Utc::now(),
                    stop_reason: None,
                    frozen_journal_folder: None,
                    state: StoppedRecordingState::Queued { ahead: 99 },
                });
            }
        }

        // Simulate j1 reserved/running in daemon worker: s2 should see ahead == 1
        // (waiting behind running j1), and s_revoked is excluded as finished.
        {
            let mut jobs = lock(&d.shared.jobs);
            jobs.running = Some(JobProgress {
                job_id: j1.to_string(),
                kind: RECORD_FINAL_KIND.into(),
                phase: "started".into(),
                meeting_id: None,
                fraction: None,
                failure_attempt: None,
                message: None,
                retention_stop: None,
            });
        }
        let (changed, _) = rerank_queued_stopped(&d.shared);
        assert!(changed);
        {
            let store = lock(d.shared.test_stopped());
            let e2 = store.entries.iter().find(|e| e.session_id == s2).unwrap();
            assert_eq!(e2.state, StoppedRecordingState::Queued { ahead: 1 });
        }

        // Out-of-order older rerank_gen is rejected.
        let mut stale_ranks = HashMap::new();
        stale_ranks.insert(s2.to_owned(), 42);
        let (changed, applied) =
            crate::daemon::update_queued_stopped_ranks(&d.shared, 0, u64::MAX, &stale_ranks);
        assert!(!changed && !applied);

        // Session with newer session_retry_gen > scan_retry_gen is fenced out.
        let newer_gen = d.shared.rerank_gen.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let mut store = lock(d.shared.test_stopped());
            store.session_retry_gen.insert(s2.to_owned(), 10);
        }
        let (changed, applied) =
            crate::daemon::update_queued_stopped_ranks(&d.shared, newer_gen, 5, &stale_ranks);
        assert!(!changed && applied);
        {
            let store = lock(d.shared.test_stopped());
            let e2 = store.entries.iter().find(|e| e.session_id == s2).unwrap();
            assert_eq!(e2.state, StoppedRecordingState::Queued { ahead: 1 });
        }

        // Ordinary scheduler::next excludes REVOKED final job from scan.stopped.
        let scan = next(&d.shared).unwrap();
        assert!(!scan.stopped.contains_key(s_revoked));
    }

    #[tokio::test]
    async fn p3a_readonly_classifier_marks_crashed_exhausted_running_job_failed() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let queue = Queue::open(d.shared.lib.root()).unwrap();
        let session = "s-crashed-exhausted";
        let jdir = d.shared.cfg.journal_root().join(session);
        std::fs::create_dir_all(&jdir).unwrap();
        let job_id = d
            .shared
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    serde_json::json!({ "session_id": session, "journal_dir": jdir }),
                )
            })
            .unwrap();
        // Exhaust all attempts using a dead PID probe so the job stays Running on disk
        // with a dead holder at MAX_ATTEMPTS (before scheduler::next writes fail_exhausted).
        let dead_probe = broscribe_platform::fakes::FakeProcessProbe::new(999_999);
        for attempt in 1..=MAX_ATTEMPTS {
            let lease = queue
                .claim(&d.shared.lib, &job_id, &dead_probe)
                .unwrap()
                .unwrap();
            if attempt < MAX_ATTEMPTS {
                lease.fail(&d.shared.lib, "transient").unwrap();
                lease.release(&d.shared.lib).unwrap();
                // Backdate updated_at so the next attempt can claim immediately.
                let mut job = queue.get(&job_id).unwrap();
                job.updated_at -= chrono::TimeDelta::hours(1);
                let job_path = d
                    .shared
                    .lib
                    .root()
                    .join(".queue")
                    .join(job_id.as_str())
                    .join("job.json");
                std::fs::write(&job_path, serde_json::to_vec(&job).unwrap()).unwrap();
            } else {
                // Simulate a hard crash without releasing the lease.
                std::mem::forget(lease);
            }
        }
        // d.shared.probe uses PID 1 (different from dead_probe's 999_999, which is not alive).
        let snap = queue.snapshot().unwrap();
        let job = queue.get(&job_id).unwrap();
        assert_eq!(job.state, JobState::Running);
        let classifier = StoppedJobClassifier::new_readonly(&d.shared, &queue, &snap);
        assert_eq!(
            classifier.classify(&job),
            Some(StoppedRecordingState::Failed {
                error: Some(EXHAUSTED.into()),
            })
        );
    }
}
