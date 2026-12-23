//! Live preview supervision (plan §12.1, §13.1, §14.1).
//!
//! The capture engine pushes 16 kHz frames, after journaling, into a
//! [`LiveQueue`]: bounded per track (about 10 s), never blocking, dropping
//! the oldest frames when full and remembering the dropped range. A
//! dedicated sender thread feeds `broscribe-worker live <session>` on its
//! stdin from that queue; capture never touches the pipe. A reader thread
//! relays the worker's events. Until the worker reports `ready`, only its
//! `loading` lines are signs of life, and it must be ready within
//! [`LiveSettings::load_deadline`] of its start whatever it reports; after
//! that any valid line is. The supervisor kills a worker that has shown no
//! sign of life for [`LiveSettings::silence_kill`] (stopped, stuck) or
//! missed the load deadline, and restarts it with backoff while the session
//! lasts; after [`LiveSettings::load_attempts`] consecutive load timeouts it
//! gives up for the session, and a worker that reports itself terminally
//! unavailable ([`LiveEvent::Unavailable`], e.g. its live model is not
//! installed) is never restarted for the session. Every step is published
//! as a [`PreviewState`]; the panel shows a `preview_gap` for dropped audio.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use broscribe_core::maintenance::ModeLease;
use broscribe_ipc::live::{Frame, LIVE_RATE, LiveIdentitySettings, write_frame_compact_into};
use broscribe_ipc::{Event, LiveEvent, LiveFrame, LiveSink, PreviewState, Track, WorkerProblem};
use broscribe_platform_native::ipc::NonBlockingStdin;
use tokio::sync::Notify;

use crate::bus::EventBus;
use crate::daemon::lock;
use crate::shutdown::Shutdown;
use crate::worker_cmd::WorkerCommand;

#[derive(Clone, Debug)]
pub struct LiveSettings {
    /// Kill a live worker that showed no sign of life for this long.
    pub silence_kill: Duration,
    /// Keepalive frame interval when no audio flows.
    pub keepalive: Duration,
    /// First restart delay; doubles per consecutive failure.
    pub restart_backoff: Duration,
    pub restart_backoff_max: Duration,
    /// Queue length per track, seconds of audio.
    pub queue_seconds: u32,
    /// A worker that ran this long resets the restart backoff.
    pub healthy_after: Duration,
    /// A worker not ready this long after it started is killed
    /// ([`WorkerProblem::LoadTimeout`]), however many `loading` lines it
    /// wrote.
    pub load_deadline: Duration,
    /// Consecutive load timeouts after which the worker is not restarted
    /// for the rest of the session; a worker that got ready resets them.
    pub load_attempts: u32,
    /// How often `[live] identity` in `config.toml` is polled.
    pub config_poll: Duration,
    /// The companion live-speakers worker (plan D): window, hop and bounds.
    pub identity: LiveIdentitySettings,
}

impl Default for LiveSettings {
    fn default() -> Self {
        Self {
            silence_kill: Duration::from_secs(30),
            keepalive: Duration::from_secs(5),
            restart_backoff: Duration::from_secs(1),
            restart_backoff_max: Duration::from_secs(30),
            queue_seconds: 10,
            healthy_after: Duration::from_secs(60),
            load_deadline: Duration::from_secs(180),
            load_attempts: 3,
            config_poll: Duration::from_secs(1),
            identity: LiveIdentitySettings::default(),
        }
    }
}

// ---- queue ----

/// A dropped range of one track, in samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gap {
    pub track: Track,
    pub from_sample: u64,
    pub to_sample: u64,
}

impl Gap {
    /// The `preview_gap` event of recording `session_id`, the one whose
    /// queue dropped the range.
    pub fn event(self, session_id: &str) -> Event {
        let rate = f64::from(LIVE_RATE);
        Event::PreviewGap {
            session_id: session_id.to_owned(),
            track: self.track,
            from_s: self.from_sample as f64 / rate,
            to_s: self.to_sample as f64 / rate,
        }
    }
}

/// What [`LiveQueue::pop`] returned.
#[derive(Debug, PartialEq)]
pub enum Popped {
    /// The next frame, with the range dropped before it on its track.
    Frame(LiveFrame, Option<Gap>),
    Timeout,
    Closed,
}

#[derive(Default)]
struct QueueInner {
    frames: [VecDeque<LiveFrame>; 2],
    samples: [usize; 2],
    gaps: [Option<(u64, u64)>; 2],
    /// Session language spans (start sample, tag), in order; every worker
    /// receives all of them.
    languages: Vec<(u64, String)>,
    closed: bool,
}

/// Bounded drop-oldest frame queue per track.
pub struct LiveQueue {
    cap_samples: usize,
    inner: Mutex<QueueInner>,
    ready: Condvar,
}

impl LiveQueue {
    pub fn new(cap_samples: usize) -> Self {
        Self {
            cap_samples: cap_samples.max(1),
            inner: Mutex::new(QueueInner::default()),
            ready: Condvar::new(),
        }
    }

    /// Queue holding `seconds` of 16 kHz audio per track.
    pub fn with_seconds(seconds: u32) -> Self {
        Self::new(seconds as usize * LIVE_RATE as usize)
    }

    /// The oldest frame across tracks, waiting up to `timeout`.
    pub fn pop(&self, timeout: Duration) -> Popped {
        self.pop_with_stop(timeout, None)
    }

    fn pop_with_stop(&self, timeout: Duration, stopped: Option<&AtomicBool>) -> Popped {
        let deadline = Instant::now() + timeout;
        let mut q = lock(&self.inner);
        loop {
            if stopped.is_some_and(|stop| stop.load(Ordering::Acquire)) {
                return Popped::Closed;
            }
            let next = Track::ALL
                .iter()
                .filter_map(|t| q.frames[t.index()].front().map(|f| (f.start_sample, *t)))
                .min();
            if let Some((_, track)) = next {
                let t = track.index();
                if let Some(frame) = q.frames[t].pop_front() {
                    q.samples[t] -= frame.samples.len();
                    let gap = q.gaps[t].take().map(|(from, to)| Gap {
                        track,
                        from_sample: from,
                        to_sample: to,
                    });
                    return Popped::Frame(frame, gap);
                }
            }
            if q.closed {
                return Popped::Closed;
            }
            let now = Instant::now();
            if now >= deadline {
                return Popped::Timeout;
            }
            q = self
                .ready
                .wait_timeout(q, deadline - now)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
    }

    /// Wakes only this worker's sender; queued audio stays for its successor.
    fn stop_sender(&self, stopped: &AtomicBool) {
        let _queue = lock(&self.inner);
        stopped.store(true, Ordering::Release);
        self.ready.notify_all();
    }

    /// Ends the queue: pushes are ignored, pops return [`Popped::Closed`]
    /// once drained.
    pub fn close(&self) {
        lock(&self.inner).closed = true;
        self.ready.notify_all();
    }

    /// Samples queued for `track` (bounded by the capacity).
    pub fn queued_samples(&self, track: Track) -> usize {
        lock(&self.inner).samples[track.index()]
    }

    /// Records a session language span starting at `start_sample`.
    pub fn set_language(&self, start_sample: u64, language: &str) {
        lock(&self.inner)
            .languages
            .push((start_sample, language.to_owned()));
    }

    /// Language spans from the `sent`-th on.
    pub(crate) fn languages_after(&self, sent: usize) -> Vec<(u64, String)> {
        lock(&self.inner)
            .languages
            .get(sent..)
            .map(<[_]>::to_vec)
            .unwrap_or_default()
    }
}

/// The live sample at recording time `seconds`.
pub fn sample_at(seconds: f64) -> u64 {
    (seconds.max(0.0) * f64::from(LIVE_RATE)).round() as u64
}

impl LiveSink for LiveQueue {
    fn push(&self, frame: LiveFrame) {
        let mut q = lock(&self.inner);
        if q.closed || frame.samples.is_empty() {
            return;
        }
        let t = frame.track.index();
        q.samples[t] += frame.samples.len();
        q.frames[t].push_back(frame);
        while q.samples[t] > self.cap_samples {
            let Some(old) = q.frames[t].pop_front() else {
                break;
            };
            q.samples[t] -= old.samples.len();
            q.gaps[t] = Some(match q.gaps[t] {
                Some((from, _)) => (from, old.end_sample()),
                None => (old.start_sample, old.end_sample()),
            });
        }
        drop(q);
        self.ready.notify_one();
    }
}

// ---- supervisor ----

/// Receives a preview state together with its immutable recording origin.
pub type PreviewCallback = dyn Fn(&str, PreviewState) + Send + Sync;

/// Everything one live session's supervisor needs.
pub struct LiveRun {
    pub worker: WorkerCommand,
    pub library: PathBuf,
    pub admission: Arc<ModeLease>,
    /// The recording this supervisor serves: every event and preview state
    /// it produces names it, however late it arrives.
    pub session_id: String,
    pub settings: LiveSettings,
    pub queue: Arc<LiveQueue>,
    pub bus: EventBus,
    /// Set when the session ends.
    pub stop: Arc<Shutdown>,
    /// Receives availability changes with the recording they belong to
    /// (`session_id`; the daemon mirrors them in its state only while that
    /// recording owns the preview).
    pub on_preview: Arc<PreviewCallback>,
    /// Turns every recognised segment into a live turn (speaker preview).
    pub preview: Option<Arc<crate::live_identity::LivePreview>>,
}

/// Runs live workers until `run.stop` is triggered, restarting them with
/// backoff, and publishes every [`PreviewState`] on the way; `Off` once the
/// session ends.
pub async fn supervise(run: LiveRun) {
    if let Err(error) = run.admission.require_normal() {
        tracing::warn!(code = error.code(), "live preview admission failed");
        (run.on_preview)(
            &run.session_id,
            PreviewState::Unavailable {
                reason: WorkerProblem::StartFailed,
            },
        );
        return;
    }
    let run = Arc::new(run);
    let mut restarts = RestartPolicy::new("live preview", &run.settings);
    while !run.stop.is_triggered() {
        let started = Instant::now();
        // Published before the reader thread exists, so it never overwrites
        // what the worker reports.
        (run.on_preview)(
            &run.session_id,
            PreviewState::Loading {
                model: None,
                elapsed_ms: 0,
            },
        );
        // Off the reactor, which serves every client: a slow start delays
        // only the preview. `watch` ends the worker at once if the session
        // ended meanwhile.
        let starting = Arc::clone(&run);
        let worker = tokio::task::spawn_blocking(move || spawn_worker(&starting))
            .await
            .unwrap_or_else(|e| Err(std::io::Error::other(e)));
        let ended = match worker {
            Ok(worker) => watch(&run, worker).await,
            Err(e) => {
                tracing::warn!("live preview worker did not start: {e}");
                Ended {
                    problem: Some(WorkerProblem::StartFailed),
                    ready: false,
                    terminal: false,
                }
            }
        };
        let Some(reason) = ended.problem else {
            break;
        };
        if run.stop.is_triggered() {
            break;
        }
        let Some(delay) = restarts.retry_in(reason, ended.terminal, ended.ready, started.elapsed())
        else {
            (run.on_preview)(&run.session_id, PreviewState::Unavailable { reason });
            run.stop.wait().await;
            break;
        };
        (run.on_preview)(
            &run.session_id,
            PreviewState::Restarting {
                reason,
                retry_in_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            },
        );
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            () = run.stop.wait() => break,
        }
    }
    (run.on_preview)(&run.session_id, PreviewState::Off);
}

/// `base · 2^(n-1)`, at most `max`.
pub fn backoff(base: Duration, max: Duration, n: u32) -> Duration {
    let factor = 1u32 << n.saturating_sub(1).min(16);
    base.saturating_mul(factor).min(max)
}

/// Whether and when a failed worker is started again: one set of rules for
/// the live preview and the live speakers.
pub(crate) struct RestartPolicy<'a> {
    worker: &'static str,
    settings: &'a LiveSettings,
    failures: u32,
    load_timeouts: u32,
}

impl<'a> RestartPolicy<'a> {
    pub(crate) fn new(worker: &'static str, settings: &'a LiveSettings) -> Self {
        Self {
            worker,
            settings,
            failures: 0,
            load_timeouts: 0,
        }
    }

    /// The delay before the next start of a worker that ran for `ran` and
    /// failed; `None` gives up for the session: it said it cannot run
    /// (`terminal`), or its models missed the load deadline too many times
    /// in a row.
    pub(crate) fn retry_in(
        &mut self,
        reason: WorkerProblem,
        terminal: bool,
        ready: bool,
        ran: Duration,
    ) -> Option<Duration> {
        if ready {
            self.load_timeouts = 0;
        }
        if reason == WorkerProblem::LoadTimeout {
            self.load_timeouts = self.load_timeouts.saturating_add(1);
        }
        if terminal || self.load_timeouts >= self.settings.load_attempts.max(1) {
            tracing::warn!(
                worker = self.worker,
                ?reason,
                "live worker cannot run; not restarting it for this session"
            );
            return None;
        }
        if ran >= self.settings.healthy_after {
            self.failures = 0;
        }
        self.failures = self.failures.saturating_add(1);
        Some(backoff(
            self.settings.restart_backoff,
            self.settings.restart_backoff_max,
            self.failures,
        ))
    }
}

/// Signs of life of one worker, shared with its reader thread.
pub(crate) struct Life {
    /// When the worker was started.
    started: Instant,
    /// Milliseconds since `started` of the last sign of life.
    last_heard: AtomicU64,
    /// The worker reported `ready`.
    pub(crate) ready: AtomicBool,
    /// The worker reported itself terminally unavailable, and why (the
    /// first report wins).
    pub(crate) unavailable: OnceLock<WorkerProblem>,
    /// Its reader ended: the worker exited or said it cannot run.
    pub(crate) output_ended: Notify,
}

impl Life {
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
            last_heard: AtomicU64::new(0),
            ready: AtomicBool::new(false),
            unavailable: OnceLock::new(),
            output_ended: Notify::new(),
        }
    }

    pub(crate) fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub(crate) fn heard(&self) {
        self.last_heard.store(self.elapsed_ms(), Ordering::SeqCst);
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }

    /// Not ready within `load_deadline`, or no sign of life for longer than
    /// `silence`.
    pub(crate) fn overdue(
        &self,
        load_deadline: Duration,
        silence: Duration,
    ) -> Option<WorkerProblem> {
        let now = self.elapsed_ms();
        let silent = now.saturating_sub(self.last_heard.load(Ordering::SeqCst));
        if !self.is_ready() && self.started.elapsed() > load_deadline {
            Some(WorkerProblem::LoadTimeout)
        } else if Duration::from_millis(silent) > silence {
            Some(WorkerProblem::Silent)
        } else {
            None
        }
    }

    /// Waits `tick` for the supervisor's next look at the worker, or less
    /// when the session or the worker's output ends. The process may take a
    /// moment longer to exit than its output, so looks are close from then.
    pub(crate) async fn next_look(&self, tick: &mut Duration, stop: &Shutdown) {
        tokio::select! {
            () = tokio::time::sleep(*tick) => {}
            () = self.output_ended.notified() => {
                *tick = Duration::from_millis(10).min(*tick);
            }
            () = stop.wait() => {}
        }
    }
}

/// A worker process and the threads on its pipes. Dropping it kills and
/// reaps the process and joins the threads, so a start that fails half-way
/// leaves nothing behind; that blocks, so drop it off the reactor.
pub(crate) struct WorkerProcess {
    pub(crate) child: Child,
    threads: Vec<JoinHandle<()>>,
}

impl WorkerProcess {
    pub(crate) fn spawn(mut cmd: Command) -> std::io::Result<(Self, ChildStdin, ChildStdout)> {
        #[cfg(test)]
        test_support::may_start(0, "process")?;
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let pipes = (child.stdin.take(), child.stdout.take());
        let process = Self {
            child,
            threads: Vec::new(),
        };
        let (Some(stdin), Some(stdout)) = pipes else {
            return Err(std::io::Error::other("live worker pipes missing"));
        };
        Ok((process, stdin, stdout))
    }

    /// Runs `work` on a named thread that holds `admission` until it ends.
    pub(crate) fn thread(
        &mut self,
        name: &str,
        admission: &Arc<ModeLease>,
        work: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<()> {
        #[cfg(test)]
        test_support::may_start(self.threads.len() + 1, name)?;
        let admission = Arc::clone(admission);
        self.threads.push(
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || {
                    let _admission = admission;
                    work();
                })?,
        );
        Ok(())
    }
}

impl Drop for WorkerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

struct Worker {
    process: WorkerProcess,
    life: Arc<Life>,
    queue: Arc<LiveQueue>,
    sender_stop: Arc<AtomicBool>,
}

impl Drop for Worker {
    /// Before the process goes: ends the sender's queue wait without
    /// closing the recording's shared queue, whose audio is its successor's.
    fn drop(&mut self) {
        self.queue.stop_sender(&self.sender_stop);
    }
}

/// How one worker ended.
struct Ended {
    /// `None`: the session ended.
    problem: Option<WorkerProblem>,
    /// It had reported `ready`.
    ready: bool,
    /// It reported itself unavailable: never restarted for the session.
    terminal: bool,
}

fn spawn_worker(run: &LiveRun) -> std::io::Result<Worker> {
    let (process, stdin, stdout) = WorkerProcess::spawn(run.worker.std_command(
        &run.library,
        &[OsStr::new("live"), OsStr::new(&run.session_id)],
    ))?;
    let mut worker = Worker {
        process,
        life: Arc::new(Life::new()),
        queue: Arc::clone(&run.queue),
        sender_stop: Arc::new(AtomicBool::new(false)),
    };
    let stdin = NonBlockingStdin::new(stdin)?;

    let bus = run.bus.clone();
    let session_id = run.session_id.clone();
    let life = Arc::clone(&worker.life);
    let on_preview = Arc::clone(&run.on_preview);
    let preview = run.preview.clone();
    worker
        .process
        .thread("live-reader", &run.admission, move || {
            read_events(
                stdout,
                &session_id,
                &bus,
                &life,
                on_preview.as_ref(),
                preview.as_deref(),
            );
            life.output_ended.notify_one();
        })?;

    // Last: from here on the queue's audio is this worker's, so nothing may
    // fail after it.
    let queue = Arc::clone(&run.queue);
    let bus = run.bus.clone();
    let session_id = run.session_id.clone();
    let keepalive = run.settings.keepalive;
    let stopped = Arc::clone(&worker.sender_stop);
    worker
        .process
        .thread("live-sender", &run.admission, move || {
            send_frames(stdin, &session_id, &queue, &bus, keepalive, &stopped);
        })?;
    Ok(worker)
}

/// Sender thread: queue → worker stdin, keepalives when idle. Ends on this
/// worker's stop, queue closure or a broken pipe; restart keeps the queue.
struct PipeWriter<'a> {
    stdin: NonBlockingStdin,
    queue: &'a LiveQueue,
    stopped: &'a AtomicBool,
    wait_timeout: Duration,
}
impl<'a> PipeWriter<'a> {
    fn new(stdin: NonBlockingStdin, queue: &'a LiveQueue, stopped: &'a AtomicBool) -> Self {
        Self::with_wait(stdin, queue, stopped, Duration::from_secs(1))
    }

    fn with_wait(
        stdin: NonBlockingStdin,
        queue: &'a LiveQueue,
        stopped: &'a AtomicBool,
        wait_timeout: Duration,
    ) -> Self {
        Self {
            stdin,
            queue,
            stopped,
            wait_timeout,
        }
    }
}
impl Write for PipeWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        loop {
            if self.stopped.load(Ordering::Acquire) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "live worker stopped",
                ));
            }
            match self.stdin.write(bytes) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if lock(&self.queue.inner).closed {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "live queue closed",
                        ));
                    }
                    let _ = self.stdin.wait_writable(self.wait_timeout)?;
                }
                result => return result,
            }
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.stdin.flush()
    }
}
fn send_frames(
    stdin: NonBlockingStdin,
    session_id: &str,
    queue: &LiveQueue,
    bus: &EventBus,
    keepalive: Duration,
    stopped: &AtomicBool,
) {
    let mut stdin = PipeWriter::new(stdin, queue, stopped);
    let mut wire_buf = Vec::new();
    // Spans this worker has; sent before any later audio frame.
    let mut languages_sent = 0;
    // Each dropped range is published once, here: what the queue dropped as
    // soon as it is taken, a frame this worker's pipe refused when it fails.
    let lost = |f: &LiveFrame| {
        let gap = Gap {
            track: f.track,
            from_sample: f.start_sample,
            to_sample: f.end_sample(),
        };
        bus.publish(gap.event(session_id));
    };
    loop {
        let popped = queue.pop_with_stop(keepalive, Some(stopped));
        if let Popped::Frame(_, Some(gap)) = &popped {
            bus.publish(gap.event(session_id));
        }
        for (start_sample, language) in queue.languages_after(languages_sent) {
            let frame = Frame::Language {
                start_sample,
                language,
            };
            if write_frame_compact_into(&mut stdin, &frame, &mut wire_buf).is_err() {
                if let Popped::Frame(f, _) = &popped {
                    lost(f);
                }
                return;
            }
            languages_sent += 1;
        }
        match popped {
            Popped::Frame(frame, _) => {
                let frame = Frame::Audio(frame);
                if write_frame_compact_into(&mut stdin, &frame, &mut wire_buf)
                    .and_then(|()| stdin.flush())
                    .is_err()
                {
                    if let Frame::Audio(f) = &frame {
                        lost(f);
                    }
                    return;
                }
            }
            Popped::Timeout => {
                if write_frame_compact_into(&mut stdin, &Frame::Keepalive, &mut wire_buf)
                    .and_then(|()| stdin.flush())
                    .is_err()
                {
                    return;
                }
            }
            Popped::Closed => return,
        }
    }
}

/// Reader thread: worker stdout lines → events and preview states, each
/// naming `session_id`, the recording this worker serves. Before `ready`,
/// only `loading` lines are signs of life (a warning or garbage is not);
/// after it, every valid line is. A terminal `unavailable` line ends
/// reading: the worker exits after it.
fn read_events(
    stdout: ChildStdout,
    session_id: &str,
    bus: &EventBus,
    life: &Life,
    on_preview: &PreviewCallback,
    preview: Option<&crate::live_identity::LivePreview>,
) {
    let reader = BufReader::new(stdout);
    for line in reader.lines() {
        let Ok(line) = line else {
            return;
        };
        let event = match LiveEvent::parse(&line) {
            Ok(event) => event,
            Err(e) => {
                tracing::warn!("live preview: {e}");
                continue;
            }
        };
        let ready = life.is_ready();
        if ready || matches!(event, LiveEvent::Loading { .. } | LiveEvent::Ready { .. }) {
            life.heard();
        }
        match event {
            LiveEvent::Loading { model, .. } => {
                if !ready {
                    on_preview(
                        session_id,
                        PreviewState::Loading {
                            model: Some(model),
                            elapsed_ms: life.elapsed_ms(),
                        },
                    );
                }
            }
            LiveEvent::Ready { model } => {
                life.ready.store(true, Ordering::SeqCst);
                on_preview(session_id, PreviewState::Ready { model });
            }
            LiveEvent::Ack { .. } => {}
            LiveEvent::Segment(mut seg) => {
                if let Some(preview) = preview {
                    preview.on_segment(&seg);
                }
                // Word timestamps stay on the daemon's `PreviewBoard` for
                // diarization alignment; external IPC consumers never read them.
                seg.words.clear();
                bus.publish(Event::LiveTranscript {
                    session_id: session_id.to_owned(),
                    segment: seg,
                });
            }
            LiveEvent::Warning { message } => {
                tracing::warn!("live preview: {message}");
            }
            LiveEvent::Unavailable { reason } => {
                let _ = life.unavailable.set(reason);
                return;
            }
        }
    }
}

/// Waits until the worker exits, shows no sign of life, misses the load
/// deadline, reports itself unavailable or the session ends; then ends what
/// is left of it.
async fn watch(run: &LiveRun, mut worker: Worker) -> Ended {
    let settings = &run.settings;
    let mut tick = Duration::from_secs(1)
        .min(settings.silence_kill)
        .min(settings.load_deadline);
    let life = Arc::clone(&worker.life);
    let problem = loop {
        match worker.process.child.try_wait() {
            Ok(Some(status)) => {
                tracing::warn!("live preview worker exited ({status})");
                break Some(WorkerProblem::Exited);
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!("live preview worker: {e}");
                break Some(WorkerProblem::Exited);
            }
        }
        if run.stop.is_triggered() {
            break None;
        }
        if let Some(&reason) = life.unavailable.get() {
            break Some(reason);
        }
        if let Some(problem) = life.overdue(settings.load_deadline, settings.silence_kill) {
            tracing::warn!(?problem, "live preview worker overdue; ending it");
            break Some(problem);
        }
        life.next_look(&mut tick, &run.stop).await;
    };
    // Killed, reaped and joined off the reactor: nothing of this worker is
    // published after this returns.
    let _ = tokio::task::spawn_blocking(move || drop(worker)).await;
    // A worker that said it cannot run is terminal, whichever way its end
    // was noticed first (exit, kill, or the line read after the exit).
    let (problem, terminal) = match (problem, life.unavailable.get()) {
        (Some(_), Some(&reason)) => (Some(reason), true),
        (problem, _) => (problem, false),
    };
    Ended {
        problem,
        ready: life.is_ready(),
        terminal,
    }
}

#[cfg(test)]
#[path = "../tests/fixtures/compile_live_timing_worker.rs"]
mod timing_fixture;

/// Synthetic native-Rust children shared by the live protocol and daemon tests.
#[cfg(test)]
pub(crate) mod test_support {
    use super::WorkerCommand;

    thread_local! {
        /// The launch that fails next on this thread: 0 for the process,
        /// then its threads in the order they start.
        pub(crate) static FAILS_TO_START: std::cell::Cell<Option<usize>> =
            const { std::cell::Cell::new(None) };
    }

    pub(super) fn may_start(launch: usize, name: &str) -> std::io::Result<()> {
        if FAILS_TO_START.get() == Some(launch) {
            FAILS_TO_START.set(None);
            return Err(std::io::Error::other(format!("synthetic failure: {name}")));
        }
        Ok(())
    }

    /// Handle to the once-compiled, once-warmed std-only timing child.
    #[derive(Clone, Copy)]
    pub(crate) struct TimingWorker {
        program: &'static std::path::Path,
    }

    impl TimingWorker {
        pub(crate) fn new() -> Self {
            Self {
                program: super::timing_fixture::compiled_live_timing_worker(),
            }
        }

        pub(crate) fn command(&self, args: &[&str]) -> WorkerCommand {
            WorkerCommand {
                program: self.program.to_path_buf(),
                prefix: args.iter().map(|arg| (*arg).into()).collect(),
                data_dir_override: None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::TimingWorker;
    use super::*;

    #[test]
    fn fixture_finds_msvc_linker_beside_the_compiler() {
        let git = tempfile::tempdir().unwrap();
        let msvc = tempfile::tempdir().unwrap();
        for path in [git.path().join("link.exe"), msvc.path().join("cl.exe")] {
            std::fs::write(path, b"synthetic").unwrap();
        }
        let path = std::env::join_paths([git.path(), msvc.path()]).unwrap();
        assert_eq!(timing_fixture::msvc_linker_on_path(&path), None);
        let linker = msvc.path().join("link.exe");
        std::fs::write(&linker, b"synthetic").unwrap();
        assert_eq!(timing_fixture::msvc_linker_on_path(&path), Some(linker));
    }

    fn frame(track: Track, start: u64, n: usize) -> LiveFrame {
        LiveFrame {
            track,
            start_sample: start,
            samples: vec![0.1; n],
        }
    }

    #[test]
    fn full_queue_drops_oldest_and_reports_the_gap() {
        let q = LiveQueue::new(300);
        for i in 0..5 {
            q.push(frame(Track::Mic, i * 100, 100));
        }
        assert_eq!(q.queued_samples(Track::Mic), 300);
        match q.pop(Duration::ZERO) {
            Popped::Frame(f, gap) => {
                assert_eq!(f.start_sample, 200);
                assert_eq!(
                    gap,
                    Some(Gap {
                        track: Track::Mic,
                        from_sample: 0,
                        to_sample: 200
                    })
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(q.pop(Duration::ZERO), Popped::Frame(_, None)));
    }

    #[test]
    fn tracks_interleave_by_time_and_close_drains() {
        let q = LiveQueue::new(1000);
        q.push(frame(Track::System, 50, 10));
        q.push(frame(Track::Mic, 0, 10));
        q.push(frame(Track::Mic, 100, 10));
        let order: Vec<(Track, u64)> = (0..3)
            .map(|_| match q.pop(Duration::ZERO) {
                Popped::Frame(f, _) => (f.track, f.start_sample),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(
            order,
            [(Track::Mic, 0), (Track::System, 50), (Track::Mic, 100)]
        );
        assert_eq!(q.pop(Duration::from_millis(10)), Popped::Timeout);
        q.close();
        q.push(frame(Track::Mic, 200, 10));
        assert_eq!(q.pop(Duration::from_secs(5)), Popped::Closed);
    }

    #[test]
    fn push_never_blocks_without_a_consumer() {
        let q = LiveQueue::with_seconds(1);
        let start = Instant::now();
        for i in 0..10_000u64 {
            q.push(frame(Track::System, i * 1600, 1600));
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(q.queued_samples(Track::System) <= LIVE_RATE as usize);
    }

    #[test]
    fn backoff_doubles_up_to_the_cap() {
        let b = |n| backoff(Duration::from_secs(1), Duration::from_secs(30), n);
        assert_eq!(b(1), Duration::from_secs(1));
        assert_eq!(b(3), Duration::from_secs(4));
        assert_eq!(b(10), Duration::from_secs(30));
    }

    #[test]
    fn restart_policy_gives_up_only_on_load_timeouts_in_a_row_or_a_terminal_problem() {
        use WorkerProblem::{Exited, LoadTimeout, ModelMissing};
        let settings = LiveSettings {
            load_attempts: 2,
            ..Default::default()
        };
        let (short, healthy) = (Duration::ZERO, settings.healthy_after);
        let mut p = RestartPolicy::new("synthetic", &settings);
        let secs = |n| Some(Duration::from_secs(n));
        assert_eq!(p.retry_in(LoadTimeout, false, false, short), secs(1));
        assert_eq!(p.retry_in(Exited, false, true, short), secs(2));
        assert_eq!(p.retry_in(LoadTimeout, false, false, healthy), secs(1));
        assert_eq!(p.retry_in(LoadTimeout, false, false, short), None);
        let mut p = RestartPolicy::new("synthetic", &settings);
        assert_eq!(p.retry_in(ModelMissing, true, true, healthy), None);
    }

    /// Exercises `PipeWriter` waiting across multiple poll intervals (production
    /// uses 1 s; shortened to 50 ms here against a 120 ms consumer delay).
    #[test]
    fn record_pipe_writer_waits_beyond_one_second_for_consumer() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("received");
        let worker = TimingWorker::new().command(&["save-stdin", "120", path.to_str().unwrap()]);
        let mut child = worker
            .std_command(tmp.path(), &[])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = NonBlockingStdin::new(child.stdin.take().unwrap()).unwrap();
        let queue = LiveQueue::new(1);
        let stopped = AtomicBool::new(false);
        let mut pipe = PipeWriter::with_wait(stdin, &queue, &stopped, Duration::from_millis(50));
        pipe.write_all(&vec![42; 1_000_000]).unwrap();
        drop(pipe);
        assert!(child.wait().unwrap().success());
        assert_eq!(std::fs::metadata(path).unwrap().len(), 1_000_000);
    }

    /// Every worker the sender feeds, a restarted one included, gets every
    /// language span before the audio popped after it.
    #[test]
    fn record_live_sender_forwards_language_spans_to_each_worker() {
        let tmp = tempfile::tempdir().unwrap();
        let queue = LiveQueue::new(LIVE_RATE as usize);
        queue.set_language(0, "en");
        queue.push(frame(Track::Mic, 0, 160));
        queue.set_language(sample_at(0.02), "pt");
        queue.push(frame(Track::Mic, 320, 160));
        queue.close();
        let fixture = TimingWorker::new();
        let received = |name: &str| {
            let path = tmp.path().join(name);
            let worker = fixture.command(&["save-stdin", "0", path.to_str().unwrap()]);
            let mut child = worker
                .std_command(tmp.path(), &[])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            let stdin = NonBlockingStdin::new(child.stdin.take().unwrap()).unwrap();
            send_frames(
                stdin,
                "synthetic-live",
                &queue,
                &EventBus::new(8),
                Duration::from_secs(5),
                &AtomicBool::new(false),
            );
            assert!(child.wait().unwrap().success());
            let bytes = std::fs::read(path).unwrap();
            let mut r = bytes.as_slice();
            std::iter::from_fn(|| broscribe_ipc::live::read_frame(&mut r).unwrap())
                .collect::<Vec<_>>()
        };
        let language = |start_sample, language: &str| Frame::Language {
            start_sample,
            language: language.into(),
        };
        let first = received("first");
        assert_eq!(first.len(), 4);
        assert_eq!(first[0], language(0, "en"));
        assert_eq!(first[1], language(320, "pt"));
        for (got, expected_start) in [(&first[2], 0u64), (&first[3], 320u64)] {
            match got {
                Frame::Audio(f) => {
                    assert_eq!(f.track, Track::Mic);
                    assert_eq!(f.start_sample, expected_start);
                    assert_eq!(f.samples.len(), 160);
                    assert!(
                        f.samples.iter().all(|&s| (s - 0.1).abs() <= 1.6e-5),
                        "compact PCM sample drifted past 16-bit quantization tolerance"
                    );
                }
                other => panic!("expected audio frame, got {other:?}"),
            }
        }
        // A restarted worker (the queue is drained) still gets both spans.
        assert_eq!(
            received("restarted"),
            [language(0, "en"), language(320, "pt")]
        );
    }

    #[test]
    fn record_live_sender_uses_compact_i16_and_silence_frames() {
        let tmp = tempfile::tempdir().unwrap();
        let queue = LiveQueue::new(LIVE_RATE as usize * 10);
        queue.push(LiveFrame {
            track: Track::System,
            start_sample: 0,
            samples: vec![0.25; 1600],
        });
        queue.push(LiveFrame {
            track: Track::Mic,
            start_sample: 1600,
            samples: vec![0.0; 1600],
        });
        queue.close();

        let path = tmp.path().join("compact-wire");
        let worker = TimingWorker::new().command(&["save-stdin", "0", path.to_str().unwrap()]);
        let mut child = worker
            .std_command(tmp.path(), &[])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = NonBlockingStdin::new(child.stdin.take().unwrap()).unwrap();
        send_frames(
            stdin,
            "synthetic-live",
            &queue,
            &EventBus::new(8),
            Duration::from_secs(5),
            &AtomicBool::new(false),
        );
        assert!(child.wait().unwrap().success());

        let bytes = std::fs::read(path).unwrap();
        // 1600-sample i16 frame (20 + 3200 B) + 1600-sample silence frame (20 B).
        assert_eq!(bytes.len(), (20 + 1600 * 2) + 20);
        let mut r = bytes.as_slice();
        let frames: Vec<_> =
            std::iter::from_fn(|| broscribe_ipc::live::read_frame(&mut r).unwrap()).collect();
        assert_eq!(frames.len(), 2);
        match &frames[0] {
            Frame::Audio(f) => {
                assert_eq!(f.track, Track::System);
                assert_eq!(f.start_sample, 0);
                assert_eq!(f.samples.len(), 1600);
                assert!(f.samples.iter().all(|&s| (s - 0.25).abs() <= 1.6e-5));
            }
            other => panic!("expected system audio frame, got {other:?}"),
        }
        assert_eq!(
            frames[1],
            Frame::Audio(LiveFrame {
                track: Track::Mic,
                start_sample: 1600,
                samples: vec![0.0; 1600],
            })
        );
    }

    #[tokio::test]
    async fn record_stopped_live_worker_keeps_journal_gap_free_bounds_queue_and_resumes() {
        use broscribe_capture::{
            journal::{JournalWriter, SessionMeta, Track as JournalTrack},
            timeline::{Timeline, TimelineOptions},
        };
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("started");
        let ready = LiveEvent::Ready {
            model: "synthetic".into(),
        }
        .to_line()
        .unwrap();
        let fixture = TimingWorker::new();
        let worker = fixture.command(&["stopped", marker.to_str().unwrap(), &ready]);
        let queue = Arc::new(LiveQueue::with_seconds(10));
        let bus = EventBus::new(128);
        let mut sub = bus.subscribe();
        let stop = Arc::new(Shutdown::new());
        let event_bus = bus.clone();
        let run = LiveRun {
            worker: WorkerCommand {
                data_dir_override: Some(tmp.path().join("data")),
                ..worker
            },
            library: tmp.path().join("library"),
            admission: Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &tmp.path().join("data"),
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
            session_id: "synthetic-live".into(),
            settings: LiveSettings {
                silence_kill: Duration::from_millis(150),
                keepalive: Duration::from_millis(10),
                restart_backoff: Duration::from_millis(10),
                ..Default::default()
            },
            queue: queue.clone(),
            bus: bus.clone(),
            stop: stop.clone(),
            on_preview: Arc::new(move |session_id: &str, preview| {
                event_bus.publish(Event::Preview {
                    session_id: session_id.to_owned(),
                    preview,
                });
            }),
            preview: None,
        };
        let task = tokio::spawn(async move {
            supervise(run).await;
            let _ = fixture;
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if matches!(
                    sub.next().await,
                    Some(Event::Preview {
                        preview: PreviewState::Ready { .. },
                        ..
                    })
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        let mut journal = JournalWriter::create(
            tmp.path(),
            "synthetic-live",
            SessionMeta::default(),
            5.0,
            std::process::id(),
        )
        .unwrap();
        for track in JournalTrack::ALL {
            journal.begin_segment(track, 0, None, 16000, 0).unwrap();
        }
        let samples = vec![0.125; 80_000];
        for index in 0..20u64 {
            for (track, journal_track) in [
                (Track::Mic, JournalTrack::Mic),
                (Track::System, JournalTrack::System),
            ] {
                journal
                    .append(journal_track, index * 5_000_000_000, &samples)
                    .unwrap();
                queue.push(frame(track, index * 80_000, samples.len()));
                assert!(queue.queued_samples(track) <= 160_000);
            }
        }
        let journal_dir = journal.dir().to_owned();
        journal.finish(100_000_000_000, "user").unwrap();
        let mut gap = false;
        let mut resumed = false;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !gap || !resumed {
                match sub.next().await {
                    Some(Event::PreviewGap {
                        session_id,
                        from_s,
                        to_s,
                        ..
                    }) => {
                        assert_eq!(session_id, "synthetic-live");
                        assert!(to_s > from_s);
                        gap = true;
                    }
                    Some(Event::Preview {
                        preview: PreviewState::Ready { .. },
                        ..
                    }) => resumed = true,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        stop.trigger();
        queue.close();
        task.await.unwrap();
        let manifest = broscribe_capture::journal::load_manifest(&journal_dir).unwrap();
        let timeline =
            Timeline::plan(&journal_dir, &manifest, &TimelineOptions::default()).unwrap();
        assert_eq!(timeline.frames, 1_600_000);
        for track in JournalTrack::ALL {
            assert_eq!(timeline.tracks[track.index()].gap_frames, 0);
            assert!(
                timeline
                    .read_track(track)
                    .unwrap()
                    .iter()
                    .all(|&sample| sample == 0.125)
            );
        }
    }

    /// Every dropped range is published once, whichever write failed and
    /// however many workers it took: what the queue dropped, then the frame
    /// each broken pipe refused.
    #[test]
    fn record_live_sender_reports_each_lost_range_once() {
        let tmp = tempfile::tempdir().unwrap();
        let fixture = TimingWorker::new();
        let feed = |received: &std::path::Path, dead: bool, queue: &LiveQueue, bus: &EventBus| {
            let mut child = fixture
                .command(&["save-stdin", "0", received.to_str().unwrap()])
                .std_command(tmp.path(), &[])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            // Set up while the child lives: Windows may refuse a pipe whose
            // reader is gone.
            let mut stdin = NonBlockingStdin::new(child.stdin.take().unwrap()).unwrap();
            if dead {
                child.kill().unwrap();
                child.wait().unwrap();
                // A process another test is just starting may hold a copy of
                // the pipe until its own program runs.
                while stdin.write(b"x").is_ok() {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            send_frames(
                stdin,
                "synthetic-live",
                queue,
                bus,
                Duration::from_secs(5),
                &AtomicBool::new(false),
            );
            child.wait().unwrap();
        };
        for language in [false, true] {
            let queue = LiveQueue::new(300);
            if language {
                queue.set_language(0, "en");
            }
            for i in 0..5 {
                queue.push(frame(Track::Mic, i * 100, 100));
            }
            queue.close();
            let bus = EventBus::new(16);
            let sub = bus.subscribe();
            let path = tmp.path().join(format!("received-{language}"));
            feed(&path, true, &queue, &bus);
            feed(&path, true, &queue, &bus);
            feed(&path, false, &queue, &bus);
            let mut gaps = Vec::new();
            while let Some(event) = sub.try_next() {
                if let Event::PreviewGap { from_s, to_s, .. } = event {
                    gaps.push((sample_at(from_s), sample_at(to_s)));
                }
            }
            assert_eq!(gaps, [(0, 200), (200, 300), (300, 400)], "{language}");
            assert_eq!(audio_starts(&path), [400], "{language}");
        }
    }

    /// Where each audio frame a `save-stdin` worker received starts.
    fn audio_starts(received: &std::path::Path) -> Vec<u64> {
        let bytes = std::fs::read(received).unwrap();
        let mut r = bytes.as_slice();
        std::iter::from_fn(|| broscribe_ipc::live::read_frame(&mut r).unwrap())
            .filter_map(|f| match f {
                Frame::Audio(f) => Some(f.start_sample),
                _ => None,
            })
            .collect()
    }

    /// A start that fails at its last thread leaves nothing behind and took
    /// none of the audio already queued: the next worker gets all of it.
    #[test]
    fn record_live_failed_start_leaves_the_queue_to_the_next_worker() {
        let tmp = tempfile::tempdir().unwrap();
        let received = tmp.path().join("received");
        let worker = TimingWorker::new().command(&["save-stdin", "0", received.to_str().unwrap()]);
        let run = live_run(
            tmp.path(),
            worker,
            LiveSettings::default(),
            Arc::new(|_: &str, _| {}),
        );
        for i in 0..3 {
            run.queue.push(frame(Track::Mic, i * 100, 100));
        }
        test_support::FAILS_TO_START.set(Some(2));
        let failed = spawn_worker(&run).err().unwrap().to_string();
        assert_eq!(failed, "synthetic failure: live-sender", "not the last");
        assert_eq!(Arc::strong_count(&run.admission), 1, "a thread still runs");
        run.queue.close();
        let mut next = spawn_worker(&run).unwrap();
        assert!(next.process.child.wait().unwrap().success());
        assert_eq!(audio_starts(&received), [0, 100, 200]);
    }

    /// The supervisor looks as soon as a worker's output ends, not at its
    /// next tick, and then closely until the process is gone.
    #[tokio::test]
    async fn record_live_worker_exit_is_noticed_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let received = tmp.path().join("received");
        let run = live_run(
            tmp.path(),
            TimingWorker::new().command(&["save-stdin", "0", received.to_str().unwrap()]),
            LiveSettings::default(),
            Arc::new(|_: &str, _| {}),
        );
        let worker = spawn_worker(&run).unwrap();
        // It exits at the end of its input, once its pipes are set up.
        run.queue.close();
        let mut tick = Duration::from_secs(3600);
        let look = worker.life.next_look(&mut tick, &run.stop);
        tokio::time::timeout(Duration::from_secs(20), look)
            .await
            .expect("woken by the end of its output");
        assert!(tick <= Duration::from_millis(10));
    }

    /// The worker starts off the reactor thread (this test's own), so a slow
    /// start never delays a client or Stop: a start refused only on this
    /// thread still works.
    #[tokio::test]
    async fn record_live_worker_starts_off_the_reactor() {
        let ready = LiveEvent::Ready {
            model: "synthetic".into(),
        }
        .to_line()
        .unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let fixture = TimingWorker::new();
        let marker = tmp.path().join("started");
        std::fs::write(&marker, "").unwrap();
        let worker = fixture.command(&["stopped", marker.to_str().unwrap(), &ready]);
        test_support::FAILS_TO_START.set(Some(0));
        let run = supervised(worker, LiveSettings::default(), Some(fixture));
        run.until(Duration::from_secs(10), |p| {
            matches!(
                p,
                PreviewState::Ready { .. } | PreviewState::Restarting { .. }
            )
        })
        .await;
        test_support::FAILS_TO_START.set(None);
        let shown = run.finish().await;
        assert!(shown.iter().any(|(_, p)| p.is_available()), "{shown:?}");
    }

    /// A supervised synthetic worker and every preview state it published,
    /// with when.
    struct Supervised {
        _tmp: tempfile::TempDir,
        states: Arc<Mutex<Vec<(Instant, PreviewState)>>>,
        stop: Arc<Shutdown>,
        task: tokio::task::JoinHandle<()>,
    }

    fn live_run(
        root: &std::path::Path,
        worker: WorkerCommand,
        settings: LiveSettings,
        on_preview: Arc<PreviewCallback>,
    ) -> LiveRun {
        LiveRun {
            worker: WorkerCommand {
                data_dir_override: Some(root.join("data")),
                ..worker
            },
            library: root.join("library"),
            admission: Arc::new(
                ModeLease::acquire(&root.join("data"), ModeLease::DEFAULT_WAIT).unwrap(),
            ),
            session_id: "synthetic-live".into(),
            settings,
            queue: Arc::new(LiveQueue::with_seconds(1)),
            bus: EventBus::new(64),
            stop: Arc::new(Shutdown::new()),
            on_preview,
            preview: None,
        }
    }

    fn supervised(
        worker: WorkerCommand,
        settings: LiveSettings,
        fixture: Option<TimingWorker>,
    ) -> Supervised {
        let tmp = tempfile::tempdir().unwrap();
        let states = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&states);
        let on_preview = Arc::new(move |session_id: &str, p| {
            assert_eq!(session_id, "synthetic-live");
            lock(&sink).push((Instant::now(), p));
        });
        let run = live_run(tmp.path(), worker, settings, on_preview);
        let stop = Arc::clone(&run.stop);
        let task = tokio::spawn(async move {
            supervise(run).await;
            // Keep the executable until every child has been reaped.
            let _ = fixture;
        });
        Supervised {
            _tmp: tmp,
            states,
            stop,
            task,
        }
    }

    impl Supervised {
        fn states(&self) -> Vec<(Instant, PreviewState)> {
            lock(&self.states).clone()
        }

        async fn until(&self, limit: Duration, done: impl Fn(&PreviewState) -> bool) {
            let found = tokio::time::timeout(limit, async {
                loop {
                    if self.states().iter().any(|(_, p)| done(p)) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            assert!(found.is_ok(), "timed out: {:?}", self.states());
        }

        /// Ends the session; the states, the final `Off` included.
        async fn finish(self) -> Vec<(Instant, PreviewState)> {
            self.stop.trigger();
            tokio::time::timeout(Duration::from_secs(5), self.task)
                .await
                .unwrap()
                .unwrap();
            lock(&self.states).clone()
        }
    }

    /// Loading lines keep a loading worker from the silence kill, but not
    /// past the total load deadline; consecutive load timeouts give up.
    #[tokio::test]
    async fn record_live_loading_worker_is_killed_at_the_load_deadline_not_for_silence() {
        let loading = LiveEvent::Loading {
            model: "synthetic".into(),
            elapsed_ms: 1,
        }
        .to_line()
        .unwrap();
        let fixture = TimingWorker::new();
        let worker = fixture.command(&["--period-ms", "20", "loading", &loading]);
        // Loading lines every 20 ms, well inside the silence limit, itself
        // well inside the load deadline.
        let load_deadline = Duration::from_millis(900);
        let run = supervised(
            worker,
            LiveSettings {
                silence_kill: Duration::from_millis(400),
                load_deadline,
                load_attempts: 2,
                restart_backoff: Duration::from_millis(10),
                restart_backoff_max: Duration::from_millis(10),
                ..Default::default()
            },
            Some(fixture),
        );
        run.until(Duration::from_secs(10), |p| {
            matches!(p, PreviewState::Unavailable { .. })
        })
        .await;
        // Given up: no worker is started again for this session.
        tokio::time::sleep(Duration::from_millis(80)).await;
        let states = run.finish().await;
        let shown: Vec<PreviewState> = states.iter().map(|(_, p)| p.clone()).collect();
        assert_eq!(
            shown[0],
            PreviewState::Loading {
                model: None,
                elapsed_ms: 0
            }
        );
        assert!(
            shown.iter().any(|p| matches!(
                p,
                PreviewState::Loading { model: Some(m), .. } if m == "synthetic"
            )),
            "{shown:?}"
        );
        let problems: Vec<&PreviewState> = shown
            .iter()
            .filter(|p| {
                matches!(
                    p,
                    PreviewState::Restarting { .. } | PreviewState::Unavailable { .. }
                )
            })
            .collect();
        assert_eq!(
            problems,
            [
                &PreviewState::Restarting {
                    reason: WorkerProblem::LoadTimeout,
                    retry_in_ms: 10
                },
                &PreviewState::Unavailable {
                    reason: WorkerProblem::LoadTimeout
                },
            ]
        );
        // Killed at the load deadline, long after the silence limit.
        let restarted = states
            .iter()
            .find(|(_, p)| matches!(p, PreviewState::Restarting { .. }))
            .unwrap()
            .0;
        assert!(
            restarted - states[0].0 >= load_deadline,
            "{:?}",
            restarted - states[0].0
        );
        let given_up = shown
            .iter()
            .position(|p| matches!(p, PreviewState::Unavailable { .. }))
            .unwrap();
        assert_eq!(shown[given_up + 1..].to_vec(), vec![PreviewState::Off]);
    }

    /// A worker that cannot run (its live model is missing, or the profile
    /// or config it was given is invalid) says so with the typed terminal
    /// line: the preview is unavailable for that reason at once, never
    /// restarting, and no second worker starts for the session. Holds both
    /// when the worker exits right after the line and when it lingers.
    #[tokio::test]
    async fn record_live_terminal_worker_problem_is_unavailable_and_never_restarted() {
        let loading = LiveEvent::Loading {
            model: "synthetic".into(),
            elapsed_ms: 0,
        }
        .to_line()
        .unwrap();
        let fixture = TimingWorker::new();
        for reason in [WorkerProblem::ModelMissing, WorkerProblem::InvalidSettings] {
            let unavailable = LiveEvent::Unavailable { reason }.to_line().unwrap();
            for mode in ["exit1", "exit0", "linger"] {
                let spawns = tempfile::tempdir().unwrap();
                let count = spawns.path().join("spawns");
                let run = supervised(
                    fixture.command(&[
                        "terminal",
                        count.to_str().unwrap(),
                        mode,
                        &loading,
                        &unavailable,
                    ]),
                    LiveSettings {
                        restart_backoff: Duration::from_millis(10),
                        restart_backoff_max: Duration::from_millis(10),
                        ..Default::default()
                    },
                    Some(fixture),
                );
                run.until(Duration::from_secs(10), |p| {
                    matches!(p, PreviewState::Unavailable { .. })
                })
                .await;
                let shown: Vec<PreviewState> =
                    run.finish().await.into_iter().map(|(_, p)| p).collect();
                let problems: Vec<&PreviewState> = shown
                    .iter()
                    .filter(|p| {
                        matches!(
                            p,
                            PreviewState::Restarting { .. } | PreviewState::Unavailable { .. }
                        )
                    })
                    .collect();
                assert_eq!(
                    problems,
                    [&PreviewState::Unavailable { reason }],
                    "{reason:?} {mode}: {shown:?}"
                );
                assert_eq!(shown.last(), Some(&PreviewState::Off), "{reason:?} {mode}");
                assert_eq!(
                    std::fs::read_to_string(&count).unwrap(),
                    "spawn\n",
                    "{reason:?} {mode}"
                );
            }
        }
    }

    /// Before `ready`, warnings and unparseable lines are no sign of life:
    /// such a worker is killed as silent long before the load deadline.
    #[tokio::test]
    async fn record_live_warnings_before_ready_do_not_keep_a_worker_alive() {
        let warning = LiveEvent::Warning {
            message: "synthetic".into(),
        }
        .to_line()
        .unwrap();
        let fixture = TimingWorker::new();
        let worker = fixture.command(&["--period-ms", "20", "unready", &warning, "not-json"]);
        let run = supervised(
            worker,
            LiveSettings {
                silence_kill: Duration::from_millis(400),
                load_deadline: Duration::from_secs(60),
                restart_backoff: Duration::from_millis(10),
                restart_backoff_max: Duration::from_millis(10),
                ..Default::default()
            },
            Some(fixture),
        );
        run.until(Duration::from_secs(5), |p| {
            matches!(p, PreviewState::Restarting { .. })
        })
        .await;
        let shown: Vec<PreviewState> = run.finish().await.into_iter().map(|(_, p)| p).collect();
        let restarting = shown
            .iter()
            .find(|p| matches!(p, PreviewState::Restarting { .. }))
            .unwrap();
        assert_eq!(
            restarting,
            &PreviewState::Restarting {
                reason: WorkerProblem::Silent,
                retry_in_ms: 10
            }
        );
        assert!(!shown.iter().any(PreviewState::is_available), "{shown:?}");
        assert_eq!(shown.last(), Some(&PreviewState::Off));
    }
}
