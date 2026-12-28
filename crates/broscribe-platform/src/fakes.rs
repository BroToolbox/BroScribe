//! Fakes for every platform trait, used in tests across the workspace.

use std::collections::{HashMap, HashSet};
use std::f32::consts::TAU;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::devices::{DeviceDetails, DeviceInfo, DeviceTransport};
use crate::dictation::*;
use crate::encoder::{AudioEncoder, EncodeSettings, EncodedTrack, EncoderTrack};
use crate::follow_up::FollowUpLauncher;
use crate::player::{
    PREPARE_TIMEOUT, PlaybackPreparation, PlaybackRequests, PreparedPlayback, ProbedPlayback,
    check_range, needs_playable_cache,
};
use crate::priority::{PriorityClass, ProcessPriority};
use crate::system::{ProcessUsage, ResourceUsage, check_web_url};
use broscribe_core::follow_up::{CalendarInviteDraft, EmailDraft, TaskDraft};

use crate::{
    AnnouncementPriority, Announcer, AppPaths, AppUiReader, AudioDevice, AudioPlayer, Autostart,
    AxChange, AxChangeCallback, AxLimits, AxNode, AxObservation, AxTree, BrowserLauncher,
    CaptureSession, ChangeCallback, Error, LibraryWatcher, MediaDecoder, MediaInfo, MenuItemSpec,
    MicCapture, MicChunk, MicSink, MicUsageMonitor, MicUser, Notifier, PcmSink, PlayerState,
    ProcessProbe, Result, SecretStore, StatusClickSender, StatusItem, SystemAudioCapture,
    SystemInfo, WatchHandle, WindowInfo, WindowInspector,
};

use broscribe_core::lock;
use serde_json::{Value, json};

/// Writes an executable script at `path` for a test to start. A child process
/// writes it: a descriptor open for writing in this process could leak into a
/// child that another test thread forks, and Linux would refuse to start the
/// script while that copy is open (`ExecutableFileBusy`).
#[cfg(unix)]
pub fn write_script(path: &Path, script: impl AsRef<std::ffi::OsStr>) {
    let written = std::process::Command::new("/bin/sh")
        .args(["-c", r#"printf %s "$1" > "$0" && chmod 755 "$0""#])
        .arg(path)
        .arg(script)
        .status()
        .unwrap();
    assert!(written.success(), "writing {}", path.display());
}

/// Waits until an ordinary writer is queued for the library lock at `root`:
/// it holds `.lock-waiters` shared from then until it gets its turn.
pub fn wait_for_queued_writer(root: &Path) {
    let gate = std::fs::File::options()
        .read(true)
        .write(true)
        .open(root.join(".lock-waiters"))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match gate.try_lock() {
            Ok(()) => gate.unlock().unwrap(),
            Err(std::fs::TryLockError::WouldBlock) => return,
            Err(e) => panic!("checking the queued writer: {e}"),
        }
        assert!(Instant::now() < deadline, "no writer queued for the lock");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Decodes every path to the same samples. `failing` decoders emit `chunks`
/// chunks first and then fail, to exercise the chain's fallback rules.
pub struct FakeDecoder {
    name: String,
    sample_rate: u32,
    samples: Vec<f32>,
    fail_after_chunks: Option<usize>,
    lost: u64,
}

impl FakeDecoder {
    /// Samples per `samples` call.
    pub const CHUNK: usize = 4096;

    pub fn new(name: &str, sample_rate: u32, samples: Vec<f32>) -> Self {
        Self {
            name: name.into(),
            sample_rate,
            samples,
            fail_after_chunks: None,
            lost: 0,
        }
    }

    /// Reports `frames` of its samples as lost audio.
    pub fn losing(self, frames: u64) -> Self {
        Self {
            lost: frames,
            ..self
        }
    }

    /// Emits `chunks` chunks of silence at 16 kHz (with `format` first when
    /// `chunks > 0`), then fails with `Error::Decode`.
    pub fn failing(name: &str, chunks: usize) -> Self {
        Self {
            name: name.into(),
            sample_rate: 16_000,
            samples: vec![0.0; chunks * Self::CHUNK],
            fail_after_chunks: Some(chunks),
            lost: 0,
        }
    }

    fn info(&self) -> MediaInfo {
        MediaInfo {
            sample_rate: self.sample_rate,
            channels: 1,
            duration_s: Some(self.samples.len() as f64 / f64::from(self.sample_rate.max(1))),
            created_at: None,
            audio_tracks: 1,
            container: "fake".into(),
            tracks: vec![crate::TrackInfo {
                index: 0,
                channels: 1,
                sample_rate: self.sample_rate,
                ..Default::default()
            }],
        }
    }
}

impl MediaDecoder for FakeDecoder {
    fn name(&self) -> &str {
        &self.name
    }

    fn probe(&self, path: &Path) -> Result<MediaInfo> {
        match self.fail_after_chunks {
            Some(_) => Err(Error::Decode(format!(
                "{}: cannot probe {}",
                self.name,
                path.display()
            ))),
            None => Ok(self.info()),
        }
    }

    fn decode(&self, path: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
        let fail = |n: usize| -> Result<MediaInfo> {
            Err(Error::Decode(format!(
                "{}: failed after {n} chunks of {}",
                self.name,
                path.display()
            )))
        };
        if self.fail_after_chunks == Some(0) {
            return fail(0);
        }
        sink.format(self.sample_rate)?;
        sink.lost(self.lost);
        for chunk in self.samples.chunks(Self::CHUNK) {
            sink.samples(chunk)?;
        }
        match self.fail_after_chunks {
            Some(n) => fail(n),
            None => Ok(self.info()),
        }
    }
}

/// Collects decoded audio.
#[derive(Debug, Default)]
pub struct CollectSink {
    pub sample_rate: Option<u32>,
    pub format_calls: u32,
    pub samples: Vec<f32>,
    pub lost: u64,
}

impl PcmSink for CollectSink {
    fn format(&mut self, sample_rate: u32) -> Result<()> {
        self.format_calls += 1;
        self.sample_rate = Some(sample_rate);
        Ok(())
    }

    fn lost(&mut self, frames: u64) {
        self.lost += frames;
    }

    fn samples(&mut self, mono: &[f32]) -> Result<()> {
        if self.sample_rate.is_none() {
            return Err(Error::Internal("samples before format".into()));
        }
        self.samples.extend_from_slice(mono);
        Ok(())
    }
}

/// Folders under one root: `data/`, `cache/`, `library/`.
pub struct FakePaths {
    pub root: PathBuf,
}

impl FakePaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl AppPaths for FakePaths {
    fn data_dir(&self) -> PathBuf {
        self.root.join("data")
    }
    fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }
    fn documents_dir(&self) -> PathBuf {
        self.root.join("Documents")
    }
    fn default_library_dir(&self) -> PathBuf {
        self.root.join("library")
    }
}

/// Reports the current PID and a configurable set of other live PIDs.
pub struct FakeProcessProbe {
    pub current: u32,
    pub alive: Mutex<HashSet<u32>>,
}

impl FakeProcessProbe {
    pub fn new(current: u32) -> Self {
        Self {
            current,
            alive: Mutex::new(HashSet::from([current])),
        }
    }

    pub fn set_alive(&self, pid: u32, alive: bool) {
        let mut set = lock(&self.alive);
        if alive {
            set.insert(pid);
        } else {
            set.remove(&pid);
        }
    }
}

impl ProcessProbe for FakeProcessProbe {
    fn is_alive(&self, pid: u32) -> bool {
        lock(&self.alive).contains(&pid)
    }
    fn current_pid(&self) -> u32 {
        self.current
    }
}

/// System-audio capture that delivers `samples` as one chunk on `start`;
/// the session then holds the sink until it is stopped.
pub struct FakeCapture {
    pub sample_rate: u32,
    pub samples: Vec<f32>,
    /// The latest `set_excluded_pids` list.
    pub excluded: Mutex<Vec<u32>>,
    /// Sessions stopped (explicitly or by drop).
    pub stopped: Arc<AtomicUsize>,
}

impl FakeCapture {
    pub fn new(sample_rate: u32, samples: Vec<f32>) -> Self {
        Self {
            sample_rate,
            samples,
            excluded: Mutex::new(Vec::new()),
            stopped: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl SystemAudioCapture for FakeCapture {
    fn set_excluded_pids(&self, pids: &[u32]) -> Result<()> {
        *lock(&self.excluded) = pids.to_vec();
        Ok(())
    }

    fn start(&self, mut sink: MicSink) -> Result<Box<dyn CaptureSession>> {
        sink(MicChunk::new(self.samples.clone(), self.sample_rate));
        Ok(Box::new(FakeCaptureSession {
            sample_rate: self.sample_rate,
            failure: None,
            sink: Some(sink),
            stopped: self.stopped.clone(),
        }))
    }
}

/// A microphone that plays a sine wave. `start` delivers `chunks` chunks of
/// `chunk_len` samples to the sink before returning; the sink then stays alive
/// until the session stops, unless `failure` is set, in which case it is
/// dropped at once and the session reports that failure (a lost device).
pub struct FakeMicCapture {
    pub devices: Vec<AudioDevice>,
    pub sample_rate: u32,
    pub frequency_hz: f32,
    pub amplitude: f32,
    pub chunk_len: usize,
    pub chunks: usize,
    pub failure: Option<String>,
    /// The `device` argument of every `start`.
    pub started: Mutex<Vec<Option<String>>>,
    /// Sessions stopped (explicitly or by drop).
    pub stopped: Arc<AtomicUsize>,
}

impl FakeMicCapture {
    /// One default device `fake-mic` at `sample_rate`; 440 Hz at amplitude
    /// 0.5, ten 100 ms chunks.
    pub fn new(sample_rate: u32) -> Self {
        Self {
            devices: vec![AudioDevice {
                id: "fake-mic".into(),
                name: "Fake microphone".into(),
                is_default: true,
                input_channels: Some(std::num::NonZeroU16::MIN),
                sample_rates: vec![sample_rate],
            }],
            sample_rate,
            frequency_hz: 440.0,
            amplitude: 0.5,
            chunk_len: (sample_rate / 10).max(1) as usize,
            chunks: 10,
            failure: None,
            started: Mutex::new(Vec::new()),
            stopped: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl MicCapture for FakeMicCapture {
    fn devices(&self) -> Result<Vec<AudioDevice>> {
        Ok(self.devices.clone())
    }

    fn start(&self, device: Option<&str>, sink: MicSink) -> Result<Box<dyn CaptureSession>> {
        self.start_with_meter(device, sink, None)
    }

    fn start_with_meter(
        &self,
        device: Option<&str>,
        mut sink: MicSink,
        meter: Option<crate::InputMeter>,
    ) -> Result<Box<dyn CaptureSession>> {
        if let Some(id) = device
            && !self.devices.iter().any(|d| d.id == id)
        {
            return Err(Error::NotFound(format!("audio input device {id}")));
        }
        if device.is_none() && self.devices.is_empty() {
            return Err(Error::NotFound("no audio input device".into()));
        }
        lock(&self.started).push(device.map(str::to_owned));
        let mut meter = meter.map(|m| m.prepare(1, self.sample_rate)).transpose()?;
        let step = TAU * self.frequency_hz / self.sample_rate as f32;
        let mut n = 0usize;
        for _ in 0..self.chunks {
            let samples: Vec<f32> = (0..self.chunk_len)
                .map(|i| self.amplitude * (step * (n + i) as f32).sin())
                .collect();
            n += self.chunk_len;
            if let Some(meter) = &mut meter {
                meter.observe(&samples, None, |s| s);
            }
            sink(MicChunk::new(samples, self.sample_rate));
        }
        let sink = if self.failure.is_some() {
            drop(sink);
            None
        } else {
            Some(sink)
        };
        Ok(Box::new(FakeCaptureSession {
            sample_rate: self.sample_rate,
            failure: self.failure.clone(),
            sink,
            stopped: self.stopped.clone(),
        }))
    }
}

struct FakeCaptureSession {
    sample_rate: u32,
    failure: Option<String>,
    sink: Option<MicSink>,
    stopped: Arc<AtomicUsize>,
}

impl CaptureSession for FakeCaptureSession {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    fn failure(&self) -> Option<String> {
        self.failure.clone()
    }
    fn stop(self: Box<Self>) -> Result<()> {
        Ok(())
    }
}

impl Drop for FakeCaptureSession {
    fn drop(&mut self) {
        self.sink = None;
        self.stopped.fetch_add(1, Ordering::SeqCst);
    }
}

/// Plays nothing; tracks position on a manual clock ([`advance`](Self::advance)).
/// Preparations go through the real request bookkeeping (cancellation,
/// supersession, ownership) with a probe that touches no file.
pub struct FakeAudioPlayer {
    /// Lower-case extensions treated as natively playable.
    pub native_extensions: Vec<String>,
    /// Length of every file.
    pub duration_s: f64,
    /// Every playback started: `(path, start_s, end_s)`.
    pub played: Vec<(PathBuf, f64, Option<f64>)>,
    /// Simulates a change immediately before the backend opens the source.
    pub before_open: Option<Box<dyn FnOnce()>>,
    /// Real time each preparation's probe takes (cancellation ends it early).
    pub probe_delay: Duration,
    /// Seconds of [`advance`](Self::advance) a started playback spends
    /// `Loading` before its position moves.
    pub loading_s: f64,
    /// Files the fake opens but cannot play whole: their preparation fails
    /// with [`PLAYBACK_NEEDS_CACHE`](crate::player::PLAYBACK_NEEDS_CACHE).
    pub needs_cache: Vec<PathBuf>,
    /// What [`AudioPlayer::ends_clips`] answers (ffplay: true).
    pub ends_clips: bool,
    requests: PlaybackRequests,
    loaded: bool,
    playing: bool,
    loading_left_s: f64,
    position_s: f64,
    rate: f32,
    end_s: Option<f64>,
}

impl FakeAudioPlayer {
    pub fn new(duration_s: f64) -> Self {
        Self {
            native_extensions: ["m4a", "mp3", "wav", "aac", "caf", "aif", "aiff", "flac"]
                .map(String::from)
                .to_vec(),
            duration_s,
            played: Vec::new(),
            before_open: None,
            probe_delay: Duration::ZERO,
            loading_s: 0.0,
            needs_cache: Vec::new(),
            ends_clips: false,
            requests: PlaybackRequests::new(),
            loaded: false,
            playing: false,
            loading_left_s: 0.0,
            position_s: 0.0,
            rate: 1.0,
            end_s: None,
        }
    }

    /// Moves the clock forward; the position moves only while playing, once
    /// loading is over.
    pub fn advance(&mut self, seconds: f64) {
        if self.playing {
            let loading = seconds.min(self.loading_left_s);
            self.loading_left_s -= loading;
            let rate = if self.end_s.is_some() { 1.0 } else { self.rate };
            self.position_s += (seconds - loading) * f64::from(rate);
        }
    }

    /// Whether a preparation was issued and neither played nor superseded.
    pub fn is_preparing(&self) -> bool {
        self.requests.is_pending()
    }

    fn limit(&self) -> f64 {
        self.end_s
            .map_or(self.duration_s, |end| end.min(self.duration_s))
    }
}

impl AudioPlayer for FakeAudioPlayer {
    fn can_play_natively(&self, path: &Path) -> bool {
        path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            self.native_extensions
                .iter()
                .any(|n| n.eq_ignore_ascii_case(e))
        })
    }

    fn prepare(&mut self, path: &Path) -> Result<PlaybackPreparation> {
        if !self.can_play_natively(path) {
            return Err(Error::Unsupported(format!(
                "playback of {}",
                path.display()
            )));
        }
        let delay = self.probe_delay;
        let duration_s = self.duration_s;
        let needs_cache = self.needs_cache.iter().any(|p| p == path);
        Ok(self.requests.begin(
            path,
            PREPARE_TIMEOUT,
            Box::new(move |path: &Path, cancel: &std::sync::atomic::AtomicBool| {
                let until = Instant::now() + delay;
                while Instant::now() < until && !cancel.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                if needs_cache {
                    return Err(needs_playable_cache(format!(
                        "{} cannot be played whole",
                        path.display()
                    )));
                }
                Ok(ProbedPlayback {
                    tracks: vec![0],
                    duration_s: Some(duration_s),
                    ..Default::default()
                })
            }),
        ))
    }

    fn play_prepared(
        &mut self,
        mut prepared: PreparedPlayback,
        start_s: f64,
        end_s: Option<f64>,
    ) -> Result<()> {
        check_range(start_s, end_s)?;
        self.requests.accept(&prepared)?;
        if let Some(before_open) = self.before_open.take() {
            before_open();
        }
        let _cache = prepared.take_open_cache()?;
        self.played
            .push((prepared.path().to_path_buf(), start_s, end_s));
        self.loaded = true;
        self.playing = true;
        self.loading_left_s = self.loading_s.max(0.0);
        self.position_s = start_s.min(self.duration_s);
        self.end_s = end_s;
        Ok(())
    }

    fn set_rate(&mut self, rate: f32) -> Result<()> {
        crate::player::check_rate(rate)?;
        self.rate = rate;
        Ok(())
    }

    fn pause(&mut self) {
        self.playing = false;
    }

    fn resume(&mut self) -> Result<()> {
        if !self.loaded {
            return Err(Error::InvalidInput("nothing to resume".into()));
        }
        self.playing = true;
        Ok(())
    }

    fn stop(&mut self) {
        self.requests.supersede();
        self.loaded = false;
        self.playing = false;
        self.loading_left_s = 0.0;
        self.end_s = None;
    }

    fn position_s(&self) -> Option<f64> {
        self.loaded.then(|| self.position_s.min(self.limit()))
    }

    fn ends_clips(&self) -> bool {
        self.ends_clips
    }

    fn is_playing(&self) -> bool {
        self.playing
    }

    fn poll(&mut self) -> PlayerState {
        if !self.loaded {
            return PlayerState::Stopped;
        }
        let limit = self.limit();
        if self.position_s >= limit {
            self.stop();
            return PlayerState::Finished { position_s: limit };
        }
        let position_s = self.position_s;
        if !self.playing {
            PlayerState::Paused { position_s }
        } else if self.loading_left_s > 0.0 {
            PlayerState::Loading { position_s }
        } else {
            PlayerState::Playing { position_s }
        }
    }
}

type FakeWatches = Mutex<Vec<(u64, PathBuf, ChangeCallback)>>;

/// Reports changes only when [`trigger`](Self::trigger)ed.
#[derive(Default)]
pub struct FakeLibraryWatcher {
    watches: Arc<FakeWatches>,
    next_id: AtomicU64,
}

impl FakeLibraryWatcher {
    /// Calls every active watch on `root` with `paths` (on this thread, while
    /// holding the watch list); returns how many were called.
    pub fn trigger(&self, root: &Path, paths: Vec<PathBuf>) -> usize {
        let watches = lock(&self.watches);
        let mut called = 0;
        for (_, watched, on_change) in watches.iter() {
            if watched == root {
                on_change(paths.clone());
                called += 1;
            }
        }
        called
    }

    /// Active watches.
    pub fn active(&self) -> usize {
        lock(&self.watches).len()
    }
}

impl LibraryWatcher for FakeLibraryWatcher {
    fn watch(&self, root: &Path, on_change: ChangeCallback) -> Result<Box<dyn WatchHandle>> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        lock(&self.watches).push((id, root.to_path_buf(), on_change));
        Ok(Box::new(FakeWatchHandle {
            id,
            watches: self.watches.clone(),
        }))
    }
}

struct FakeWatchHandle {
    id: u64,
    watches: Arc<FakeWatches>,
}

impl WatchHandle for FakeWatchHandle {
    fn stop(self: Box<Self>) {}
}

impl Drop for FakeWatchHandle {
    fn drop(&mut self) {
        lock(&self.watches).retain(|(id, _, _)| *id != self.id);
    }
}

/// Fixed machine facts (defaults: a 10-core chip with 16 GiB and 100 GiB free).
#[derive(Clone, Debug)]
pub struct FakeSystemInfo {
    pub chip: String,
    pub memory_bytes: u64,
    pub free_disk_bytes: u64,
    pub cpu_cores: usize,
    /// Known application aliases. `None` models unavailable discovery.
    pub installed_applications: Option<HashSet<String>>,
    /// Ordered preferred locale tags reported by [`SystemInfo::preferred_locales`].
    pub preferred_locales: Vec<String>,
}

impl Default for FakeSystemInfo {
    fn default() -> Self {
        Self {
            chip: "Fake Chip".into(),
            memory_bytes: 16 << 30,
            free_disk_bytes: 100 << 30,
            cpu_cores: 10,
            installed_applications: None,
            preferred_locales: Vec::new(),
        }
    }
}

impl SystemInfo for FakeSystemInfo {
    fn application_installed(&self, identities: &[String]) -> Option<bool> {
        self.installed_applications.as_ref().map(|installed| {
            identities
                .iter()
                .any(|identity| installed.contains(identity))
        })
    }

    fn preferred_locales(&self) -> Vec<String> {
        self.preferred_locales.clone()
    }

    fn chip(&self) -> String {
        self.chip.clone()
    }
    fn memory_bytes(&self) -> u64 {
        self.memory_bytes
    }
    fn free_disk_bytes(&self, _path: &Path) -> Result<u64> {
        Ok(self.free_disk_bytes)
    }
    fn cpu_cores(&self) -> usize {
        self.cpu_cores
    }
}

/// Reports whatever the test last [`set`](Self::set).
#[derive(Default)]
pub struct FakeMicUsageMonitor {
    users: Mutex<Vec<MicUser>>,
}

impl FakeMicUsageMonitor {
    pub fn new(users: Vec<MicUser>) -> Self {
        Self {
            users: Mutex::new(users),
        }
    }

    pub fn set(&self, users: Vec<MicUser>) {
        *lock(&self.users) = users;
    }
}

impl MicUsageMonitor for FakeMicUsageMonitor {
    fn mic_users(&self) -> Result<Vec<MicUser>> {
        Ok(lock(&self.users).clone())
    }
}

#[derive(Default)]
pub struct FakeWindowInspector {
    pub windows: Vec<WindowInfo>,
}

impl WindowInspector for FakeWindowInspector {
    fn windows(&self) -> Result<Vec<WindowInfo>> {
        Ok(self.windows.clone())
    }
}

type FakeObserver = (u64, u32, Vec<AxChange>, AxChangeCallback);

/// Serves hand-written trees per pid and delivers [`FakeAppUiReader::emit`]
/// notifications to registered observers on the calling thread.
#[derive(Default)]
pub struct FakeAppUiReader {
    pub trees: Mutex<HashMap<u32, AxTree>>,
    /// The Accessibility permission is withheld: every read fails.
    pub denied: bool,
    /// Apps supporting `AXManualAccessibility`, with its current value.
    pub manual: Mutex<HashMap<u32, bool>>,
    /// Every `set_manual_accessibility` call, in order.
    pub manual_calls: Mutex<Vec<(u32, bool)>>,
    /// Apps supporting `AXEnhancedUserInterface`, with its current value.
    pub enhanced: Mutex<HashMap<u32, bool>>,
    /// Every `set_enhanced_user_interface` call, in order.
    pub enhanced_calls: Mutex<Vec<(u32, bool)>>,
    pub trust_requests: AtomicUsize,
    observers: Arc<Mutex<Vec<FakeObserver>>>,
    next_observer: AtomicU64,
}

impl FakeAppUiReader {
    pub fn set_tree(&self, pid: u32, tree: AxTree) {
        lock(&self.trees).insert(pid, tree);
    }

    /// Delivers `change` from `pid` to its observers; returns how many ran.
    pub fn emit(&self, pid: u32, change: AxChange) -> usize {
        let observers = lock(&self.observers);
        let mut n = 0;
        for (_, p, changes, callback) in observers.iter() {
            if *p == pid && changes.contains(&change) {
                callback(change);
                n += 1;
            }
        }
        n
    }

    pub fn observer_count(&self) -> usize {
        lock(&self.observers).len()
    }

    fn check_trusted(&self) -> Result<()> {
        if self.denied {
            Err(Error::Unsupported(
                "accessibility permission not granted".into(),
            ))
        } else {
            Ok(())
        }
    }
}

struct FakeAxObservation {
    id: u64,
    observers: Arc<Mutex<Vec<FakeObserver>>>,
}

impl AxObservation for FakeAxObservation {}

impl Drop for FakeAxObservation {
    fn drop(&mut self) {
        lock(&self.observers).retain(|(id, ..)| *id != self.id);
    }
}

impl AppUiReader for FakeAppUiReader {
    fn is_trusted(&self) -> bool {
        !self.denied
    }

    fn request_trust(&self) -> bool {
        self.trust_requests.fetch_add(1, Ordering::SeqCst);
        !self.denied
    }

    fn snapshot(&self, pid: u32, limits: AxLimits) -> Result<AxTree> {
        self.check_trusted()?;
        let tree = lock(&self.trees)
            .get(&pid)
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("no accessible app with pid {pid}")))?;
        let mut budget = limits.max_nodes;
        let mut incomplete = tree.incomplete;
        let root = cap_ax_node(
            &tree.root,
            0,
            limits.max_depth,
            &mut budget,
            &mut incomplete,
        );
        Ok(AxTree { root, incomplete })
    }

    fn observe(
        &self,
        pid: u32,
        changes: &[AxChange],
        callback: AxChangeCallback,
    ) -> Result<Box<dyn AxObservation>> {
        self.check_trusted()?;
        let id = self.next_observer.fetch_add(1, Ordering::SeqCst);
        lock(&self.observers).push((id, pid, changes.to_vec(), callback));
        Ok(Box::new(FakeAxObservation {
            id,
            observers: Arc::clone(&self.observers),
        }))
    }

    fn manual_accessibility(&self, pid: u32) -> Result<Option<bool>> {
        self.check_trusted()?;
        Ok(lock(&self.manual).get(&pid).copied())
    }

    fn set_manual_accessibility(&self, pid: u32, enabled: bool) -> Result<()> {
        self.check_trusted()?;
        let mut manual = lock(&self.manual);
        let Some(value) = manual.get_mut(&pid) else {
            return Err(Error::Unsupported(format!(
                "pid {pid} has no AXManualAccessibility"
            )));
        };
        *value = enabled;
        lock(&self.manual_calls).push((pid, enabled));
        Ok(())
    }

    fn enhanced_user_interface(&self, pid: u32) -> Result<Option<bool>> {
        self.check_trusted()?;
        Ok(lock(&self.enhanced).get(&pid).copied())
    }

    fn set_enhanced_user_interface(&self, pid: u32, enabled: bool) -> Result<()> {
        self.check_trusted()?;
        let mut enhanced = lock(&self.enhanced);
        let Some(value) = enhanced.get_mut(&pid) else {
            return Err(Error::Unsupported(format!(
                "pid {pid} has no AXEnhancedUserInterface"
            )));
        };
        *value = enabled;
        lock(&self.enhanced_calls).push((pid, enabled));
        Ok(())
    }
}

/// Fake [`crate::VisualTileReader`] returning configured tile observations.
#[derive(Default)]
pub struct FakeVisualTileReader {
    pub permitted: bool,
    pub throttled: std::sync::atomic::AtomicBool,
    pub results: Mutex<HashMap<u32, Vec<crate::VisualTileResult>>>,
    pub calls: Mutex<Vec<(u32, Vec<crate::VisualTileQuery>)>>,
    pub cleared_pids: Mutex<Vec<Option<u32>>>,
}

impl FakeVisualTileReader {
    pub fn set_results(&self, pid: u32, results: Vec<crate::VisualTileResult>) {
        lock(&self.results).insert(pid, results);
    }
}

impl crate::VisualTileReader for FakeVisualTileReader {
    fn screen_capture_permitted(&self) -> bool {
        self.permitted
    }

    fn inspect_tiles(
        &self,
        pid: u32,
        queries: &[crate::VisualTileQuery],
    ) -> Result<crate::VisualInspectOutcome> {
        if !self.permitted || queries.is_empty() {
            return Ok(crate::VisualInspectOutcome::default());
        }
        lock(&self.calls).push((pid, queries.to_vec()));
        let throttled = self.throttled.load(std::sync::atomic::Ordering::Relaxed);
        Ok(crate::VisualInspectOutcome {
            captured: !throttled,
            active: true,
            results: lock(&self.results).get(&pid).cloned().unwrap_or_default(),
        })
    }

    fn clear_cache(&self, pid: Option<u32>) {
        lock(&self.cleared_pids).push(pid);
    }
}

/// Copies `node` within the depth and node budget, like a real snapshot,
/// recording which limit cut the tree short.
fn cap_ax_node(
    node: &AxNode,
    depth: usize,
    max_depth: usize,
    budget: &mut usize,
    incomplete: &mut crate::AxIncomplete,
) -> AxNode {
    *budget = budget.saturating_sub(1);
    let mut out = AxNode {
        children: Vec::new(),
        ..node.clone()
    };
    for child in &node.children {
        if depth + 1 > max_depth {
            incomplete.depth_cap = true;
            break;
        }
        if *budget == 0 {
            incomplete.node_cap = true;
            break;
        }
        out.children
            .push(cap_ax_node(child, depth + 1, max_depth, budget, incomplete));
    }
    out
}

#[derive(Default)]
pub struct FakeSecretStore {
    pub secrets: Mutex<HashMap<String, String>>,
}

impl SecretStore for FakeSecretStore {
    fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(lock(&self.secrets).get(key).cloned())
    }
    fn set(&self, key: &str, value: &str) -> Result<()> {
        lock(&self.secrets).insert(key.into(), value.into());
        Ok(())
    }
    fn delete(&self, key: &str) -> Result<()> {
        lock(&self.secrets).remove(key);
        Ok(())
    }
}

/// Process trees without OS containment: the leader alone is killed and
/// reaped through [`std::process::Child`]; calls are counted for tests.
#[derive(Default)]
pub struct FakeProcessTreeControl {
    pub prepared: AtomicUsize,
    pub attached: AtomicUsize,
    /// Makes the next `attach` fail (the caller must then reap the child).
    pub fail_attach: std::sync::atomic::AtomicBool,
    kills: Arc<AtomicUsize>,
}

impl FakeProcessTreeControl {
    /// Trees killed so far (each at most once).
    pub fn kills(&self) -> usize {
        self.kills.load(Ordering::SeqCst)
    }
}

impl crate::ProcessTreeControl for FakeProcessTreeControl {
    fn prepare(&self, _command: &mut std::process::Command) -> Result<()> {
        self.prepared.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn attach(&self, _child: &std::process::Child) -> Result<Box<dyn crate::ProcessTreeHandle>> {
        if self.fail_attach.swap(false, Ordering::SeqCst) {
            return Err(Error::Internal(
                "synthetic process-tree attach failure".into(),
            ));
        }
        self.attached.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeProcessTree {
            kills: Arc::clone(&self.kills),
            killed: false,
        }))
    }
}

struct FakeProcessTree {
    kills: Arc<AtomicUsize>,
    killed: bool,
}

impl crate::ProcessTreeHandle for FakeProcessTree {
    fn leader_exited(&mut self, child: &mut std::process::Child) -> Result<bool> {
        child
            .try_wait()
            .map(|status| status.is_some())
            .map_err(|e| Error::io("checking a fake process tree", e))
    }
    fn kill_tree(&mut self, child: &mut std::process::Child) -> Result<()> {
        if !self.killed {
            self.killed = true;
            self.kills.fetch_add(1, Ordering::SeqCst);
        }
        if child.try_wait().ok().flatten().is_none() {
            let _ = child.kill();
        }
        Ok(())
    }
}

/// Fixed TLS policy; `None` behaves like an unreadable OS store.
#[derive(Default)]
pub struct FakeTrustStore {
    pub policy: Mutex<Option<crate::TlsTrust>>,
    pub reads: AtomicUsize,
}

impl crate::TrustStore for FakeTrustStore {
    fn tls_trust(&self) -> Result<crate::TlsTrust> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        match lock(&self.policy).clone() {
            Some(policy) if policy.root_count() != 0 => Ok(policy),
            _ => Err(Error::Unsupported(
                "synthetic trust store has no root certificates".into(),
            )),
        }
    }
}

/// Records opened URLs; refuses non-web URLs like the real launchers.
#[derive(Default)]
pub struct FakeBrowserLauncher {
    pub opened: Mutex<Vec<String>>,
}

impl BrowserLauncher for FakeBrowserLauncher {
    fn open(&self, url: &str) -> Result<()> {
        check_web_url(url)?;
        lock(&self.opened).push(url.into());
        Ok(())
    }
}

/// Records follow-up drafts. Like the real launchers it renders each draft
/// first, so a draft that would be rejected there is rejected here.
#[derive(Default)]
pub struct FakeFollowUpLauncher {
    pub mail: Mutex<Vec<EmailDraft>>,
    pub invites: Mutex<Vec<CalendarInviteDraft>>,
    pub reminders: Mutex<Vec<TaskDraft>>,
    /// Whether [`FollowUpLauncher::supports_native_reminders`] answers yes.
    pub native_reminders: bool,
    /// When set, every call that would open or create something fails with it.
    pub failure: Mutex<Option<String>>,
}

impl FakeFollowUpLauncher {
    pub fn with_native_reminders() -> Self {
        Self {
            native_reminders: true,
            ..Self::default()
        }
    }

    fn check_failure(&self) -> Result<()> {
        match lock(&self.failure).clone() {
            Some(message) => Err(Error::Internal(message)),
            None => Ok(()),
        }
    }
}

impl FollowUpLauncher for FakeFollowUpLauncher {
    fn open_mail_draft(&self, draft: &EmailDraft) -> Result<()> {
        draft.render_eml()?;
        self.check_failure()?;
        lock(&self.mail).push(draft.clone());
        Ok(())
    }

    fn open_calendar_invite(&self, draft: &CalendarInviteDraft) -> Result<()> {
        draft.render_ics()?;
        self.check_failure()?;
        lock(&self.invites).push(draft.clone());
        Ok(())
    }

    fn supports_native_reminders(&self) -> bool {
        self.native_reminders
    }

    fn create_reminders(&self, tasks: &[TaskDraft]) -> Result<usize> {
        if !self.native_reminders {
            return Err(Error::Unsupported("reminders are unavailable".into()));
        }
        crate::follow_up::validate_task_drafts(tasks)?;
        self.check_failure()?;
        lock(&self.reminders).extend_from_slice(tasks);
        Ok(tasks.len())
    }
}

pub struct FakeSystemSettings {
    pub host: crate::HostPlatform,
    pub supported: Vec<crate::SettingsPane>,
    pub opened: Mutex<Vec<crate::SettingsPane>>,
    pub notifications_permission: Option<&'static str>,
}

impl crate::SystemSettingsOpener for FakeSystemSettings {
    fn host_platform(&self) -> crate::HostPlatform {
        self.host
    }

    fn notifications_permission(&self) -> Option<&'static str> {
        self.notifications_permission
    }

    fn supports(&self, pane: crate::SettingsPane) -> bool {
        self.supported.contains(&pane)
    }

    fn open(&self, pane: crate::SettingsPane) -> Result<()> {
        if !self.supports(pane) {
            return Err(Error::Unsupported(
                "system settings pane unavailable".into(),
            ));
        }
        lock(&self.opened).push(pane);
        Ok(())
    }
}

#[derive(Default)]
pub struct FakeAutostart {
    pub enabled: Mutex<bool>,
    pub login_registration_path: Option<PathBuf>,
    pub login_job: Mutex<crate::LoginJob>,
    pub login_job_profile: Mutex<Option<bool>>,
    pub agent_status: Mutex<Option<crate::AgentServiceStatus>>,
    pub agent_install_location_advisory: std::sync::atomic::AtomicBool,
    pub starts: AtomicUsize,
    pub stops: AtomicUsize,
}

impl Autostart for FakeAutostart {
    fn agent_install_location_advisory(&self) -> bool {
        self.agent_install_location_advisory.load(Ordering::SeqCst)
    }

    fn agent_status(&self) -> Result<crate::AgentServiceStatus> {
        use crate::AgentServiceStatus::{NotInstalled, Stopped};
        Ok(lock(&self.agent_status).unwrap_or(if self.is_enabled()? {
            Stopped
        } else {
            NotInstalled
        }))
    }
    fn is_enabled(&self) -> Result<bool> {
        Ok(*lock(&self.enabled))
    }
    fn set_enabled(&self, enabled: bool) -> Result<()> {
        let registration =
            self.lock_login_registration(crate::LoginRegistrationGuard::DEFAULT_WAIT)?;
        self.set_enabled_with_registration(enabled, &registration)
    }
    fn set_enabled_with_registration(
        &self,
        enabled: bool,
        _: &crate::LoginRegistrationGuard,
    ) -> Result<()> {
        *lock(&self.enabled) = enabled;
        Ok(())
    }
    fn start(&self) -> Result<()> {
        let registration =
            self.lock_login_registration(crate::LoginRegistrationGuard::DEFAULT_WAIT)?;
        self.start_with_registration(&registration)
    }
    fn start_with_registration(&self, _: &crate::LoginRegistrationGuard) -> Result<()> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn stop(&self) -> Result<()> {
        let registration =
            self.lock_login_registration(crate::LoginRegistrationGuard::DEFAULT_WAIT)?;
        self.stop_login_job(&registration)
    }
    fn stop_login_job(&self, _: &crate::LoginRegistrationGuard) -> Result<()> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn lock_login_registration(&self, wait: Duration) -> Result<crate::LoginRegistrationGuard> {
        self.login_registration_path.as_deref().map_or_else(
            || Ok(crate::LoginRegistrationGuard::default()),
            |path| crate::LoginRegistrationGuard::acquire(path, wait),
        )
    }
    fn login_job(&self, _: &std::path::Path) -> crate::LoginJob {
        *lock(&self.login_job)
    }
    fn login_job_matches(&self, _: &std::path::Path) -> Option<bool> {
        *lock(&self.login_job_profile)
    }
}

#[derive(Default)]
pub struct FakeAgentInstanceProbe {
    pub held: std::sync::atomic::AtomicBool,
}

impl crate::AgentInstanceProbe for FakeAgentInstanceProbe {
    fn is_held(&self, _: &std::path::Path) -> std::io::Result<bool> {
        Ok(self.held.load(Ordering::SeqCst))
    }
}

type NotificationCallback = Arc<dyn Fn(crate::system::NotificationAction) + Send + Sync>;

struct FakePost {
    callback: NotificationCallback,
    pending: bool,
}

/// Records notifications as `(title, body)`.
#[derive(Clone, Default)]
pub struct FakeNotifier {
    pub sent: Arc<Mutex<Vec<(String, String)>>>,
    pub notification_labels: Arc<Mutex<Vec<crate::system::NotificationLabels>>>,
    pub authorization: Arc<Mutex<crate::system::NotificationAuthorization>>,
    pub authorization_answer: Arc<Mutex<Option<crate::system::NotificationAuthorization>>>,
    pub authorization_requests: Arc<AtomicUsize>,
    pub delivery: Arc<Mutex<Option<crate::system::NotificationDelivery>>>,
    pub actions: Arc<Mutex<Vec<crate::system::Notification>>>,
    callbacks: Arc<Mutex<std::collections::BTreeMap<String, FakePost>>>,
    unmatched_action: Arc<Mutex<Option<NotificationCallback>>>,
}

impl FakeNotifier {
    /// Simulate opening a notification whose original app process quit.
    pub fn act_on_retained(&self, id: &str, action: &str) -> bool {
        let callback = lock(&self.unmatched_action).clone();
        Self::dispatch(callback, id, action)
    }

    pub fn act(&self, id: &str, action: &str) -> bool {
        let callback = lock(&self.callbacks).get_mut(id).map(|post| {
            post.pending = false;
            post.callback.clone()
        });
        Self::dispatch(callback, id, action)
    }

    fn dispatch(callback: Option<NotificationCallback>, id: &str, action: &str) -> bool {
        if let Some(callback) = callback {
            callback(crate::system::NotificationAction {
                id: id.into(),
                action: action.into(),
            });
            true
        } else {
            false
        }
    }
}

impl Notifier for FakeNotifier {
    fn set_notification_labels(&self, labels: crate::system::NotificationLabels) {
        lock(&self.notification_labels).push(labels);
    }

    fn update_pending_text(&self, id: &str, title: String, body: String) {
        if !lock(&self.callbacks)
            .get(id)
            .is_some_and(|post| post.pending)
        {
            return;
        }
        if let Some(post) = lock(&self.actions)
            .iter_mut()
            .rev()
            .find(|post| post.id == id)
        {
            post.title = title;
            post.body = body;
        }
    }

    fn authorization(&self) -> crate::system::NotificationAuthorization {
        *lock(&self.authorization)
    }

    fn request_authorization(&self) -> crate::system::NotificationAuthorization {
        self.authorization_requests.fetch_add(1, Ordering::SeqCst);
        if let Some(answer) = *lock(&self.authorization_answer) {
            *lock(&self.authorization) = answer;
        }
        self.authorization()
    }

    fn notify(&self, title: &str, body: &str) -> Result<()> {
        lock(&self.sent).push((title.into(), body.into()));
        Ok(())
    }

    fn notify_actionable(
        &self,
        notification: crate::system::Notification,
        callback: NotificationCallback,
    ) -> Result<crate::system::NotificationDelivery> {
        use crate::system::NotificationDelivery;
        let delivery = lock(&self.delivery).unwrap_or(NotificationDelivery::Denied);
        lock(&self.callbacks).insert(
            notification.id.clone(),
            FakePost {
                callback,
                pending: delivery == NotificationDelivery::Pending,
            },
        );
        lock(&self.actions).push(notification);
        Ok(delivery)
    }

    fn set_unmatched_action_handler(&self, callback: NotificationCallback) {
        *lock(&self.unmatched_action) = Some(callback);
    }

    fn withdraw(&self, id: &str) -> Result<()> {
        lock(&self.callbacks).remove(id);
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct FakeJumpList(pub Arc<Mutex<Vec<Vec<crate::shell::DockItem>>>>);

impl crate::shell::JumpList for FakeJumpList {
    fn replace(&self, items: &[crate::shell::DockItem]) -> Result<()> {
        lock(&self.0).push(items.to_vec());
        Ok(())
    }
}

/// Records what the app shows; [`click`](Self::click) plays a menu click.
#[derive(Debug)]
pub struct FakeStatusItem {
    pub title: String,
    pub icon: crate::ui::StatusIcon,
    pub menu: Vec<MenuItemSpec>,
    pub badge_count: usize,
    pub taskbar_states: Arc<Mutex<Vec<crate::TaskbarState>>>,
    pub taskbar_descriptions: Arc<Mutex<Vec<&'static str>>>,
    /// The next title or taskbar update fails, as with a tray host that
    /// stopped answering.
    pub refuse_next: bool,
    clicks: StatusClickSender,
}

impl FakeStatusItem {
    pub fn new(clicks: StatusClickSender) -> Self {
        Self {
            title: String::new(),
            icon: crate::ui::StatusIcon::Idle,
            menu: Vec::new(),
            badge_count: 0,
            taskbar_states: Arc::default(),
            taskbar_descriptions: Arc::default(),
            refuse_next: false,
            clicks,
        }
    }

    fn refused(&mut self) -> Result<()> {
        if std::mem::take(&mut self.refuse_next) {
            return Err(Error::Internal("synthetic tray refusal".into()));
        }
        Ok(())
    }

    /// The text the menu bar exposes for tooltips and assistive technology.
    pub fn display_title(&self) -> String {
        self.title.clone()
    }

    /// Sends `id` on the click channel if the menu has that item enabled.
    pub fn click(&self, id: &str) -> bool {
        let clickable = self
            .menu
            .iter()
            .any(|item| item.id == id && item.enabled && !item.is_separator());
        clickable && self.clicks.unbounded_send(id.to_owned()).is_ok()
    }

    /// Sends the enabled default menu item's id on the click channel, if any.
    /// Never falls back to the first enabled item.
    pub fn activate(&self) -> bool {
        let Some(item) = crate::ui::default_menu_item(&self.menu) else {
            return false;
        };
        self.clicks.unbounded_send(item.id.clone()).is_ok()
    }

    /// Secondary activation (Linux middle-click) follows the same rule as
    /// [`activate`](Self::activate).
    pub fn secondary_activate(&self) -> bool {
        self.activate()
    }
}

impl StatusItem for FakeStatusItem {
    fn set_title(&mut self, title: &str) -> Result<()> {
        self.refused()?;
        self.title = title.into();
        Ok(())
    }
    fn set_icon(&mut self, icon: crate::ui::StatusIcon) -> Result<()> {
        self.icon = icon;
        Ok(())
    }
    fn set_menu(&mut self, items: Vec<MenuItemSpec>) -> Result<()> {
        self.menu = items;
        Ok(())
    }
    fn set_badge_count(&mut self, n: usize) -> Result<()> {
        self.badge_count = n;
        Ok(())
    }

    fn set_taskbar_state(
        &mut self,
        _window: &dyn crate::overlay::HasWindowHandle,
        state: crate::TaskbarState,
        description: &'static str,
    ) -> Result<()> {
        lock(&self.taskbar_states).push(state);
        lock(&self.taskbar_descriptions).push(description);
        self.refused()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyCall {
    Started(HotkeyBindings),
    BindingsChanged(HotkeyBindings),
    CancelActive(bool),
    Released,
}

type FakeHotkeyState = Mutex<(HotkeyBindings, bool, HotkeyCallback)>;

#[derive(Default)]
pub struct FakeGlobalHotkeyMonitor {
    pub desktop_shortcuts: Arc<Mutex<Option<crate::DesktopShortcuts>>>,
    pub permissions: HotkeyPermissions,
    pub registration_issues: Mutex<Vec<HotkeyRegistrationIssue>>,
    /// While set, starting or changing registrations fails as a whole.
    pub refuse: Arc<std::sync::atomic::AtomicBool>,
    calls: Arc<Mutex<Vec<HotkeyCall>>>,
    active: Mutex<std::sync::Weak<FakeHotkeyState>>,
}

impl FakeGlobalHotkeyMonitor {
    pub fn calls(&self) -> Vec<HotkeyCall> {
        lock(&self.calls).clone()
    }

    /// Reports whether this action reached a live, configured subscription.
    pub fn emit(&self, action: HotkeyAction) -> bool {
        let Some(active) = lock(&self.active).upgrade() else {
            return false;
        };
        let callback = {
            let (bindings, cancel, callback) = &*lock(&active);
            let enabled = match action {
                HotkeyAction::HoldDown | HotkeyAction::HoldUp => bindings.hold.is_some(),
                HotkeyAction::Toggle => bindings.toggle.is_some(),
                HotkeyAction::AiToggle => bindings.ai.is_some(),
                HotkeyAction::Cancel => *cancel,
                HotkeyAction::Interrupted(_) | HotkeyAction::RegistrationChanged => true,
            };
            enabled.then(|| callback.clone())
        };
        if let Some(callback) = callback {
            callback(action);
            return true;
        }
        false
    }
}

fn effective_bindings(
    mut bindings: HotkeyBindings,
    issues: &[HotkeyRegistrationIssue],
) -> HotkeyBindings {
    for issue in issues {
        match issue.kind {
            HotkeyKind::Hold => bindings.hold = None,
            HotkeyKind::Toggle => bindings.toggle = None,
            HotkeyKind::AiToggle => bindings.ai = None,
        }
    }
    bindings
}

struct FakeHotkeySubscription {
    desktop_shortcuts: Arc<Mutex<Option<crate::DesktopShortcuts>>>,
    state: Arc<FakeHotkeyState>,
    calls: Arc<Mutex<Vec<HotkeyCall>>>,
    issues: Vec<HotkeyRegistrationIssue>,
    refuse: Arc<std::sync::atomic::AtomicBool>,
}

impl HotkeySubscription for FakeHotkeySubscription {
    fn desktop_shortcuts(&self) -> Option<crate::DesktopShortcuts> {
        lock(&self.desktop_shortcuts).clone()
    }

    fn set_bindings(&self, bindings: HotkeyBindings) -> Result<HotkeyRegistrationReport> {
        if self.refuse.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::InvalidInput(
                "the fake refuses these shortcuts".into(),
            ));
        }
        lock(&self.state).0 = effective_bindings(bindings, &self.issues);
        lock(&self.calls).push(HotkeyCall::BindingsChanged(bindings));
        Ok(HotkeyRegistrationReport {
            failed: self.issues.clone(),
        })
    }

    fn set_cancel_active(&self, active: bool) -> Result<()> {
        lock(&self.state).1 = active;
        lock(&self.calls).push(HotkeyCall::CancelActive(active));
        Ok(())
    }
}

impl Drop for FakeHotkeySubscription {
    fn drop(&mut self) {
        lock(&self.calls).push(HotkeyCall::Released);
    }
}

impl GlobalHotkeyMonitor for FakeGlobalHotkeyMonitor {
    fn capabilities(&self) -> HotkeyCapabilities {
        HotkeyCapabilities {
            hold_supported: true,
            cancel_supported: true,
            ..HotkeyCapabilities::default()
        }
    }

    fn permissions(&self) -> HotkeyPermissions {
        self.permissions
    }

    fn start(
        &self,
        bindings: HotkeyBindings,
        on_event: HotkeyCallback,
    ) -> Result<(Box<dyn HotkeySubscription>, HotkeyRegistrationReport)> {
        if self.refuse.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::InvalidInput(
                "the fake refuses these shortcuts".into(),
            ));
        }
        let mut active = lock(&self.active);
        if active.strong_count() != 0 {
            return Err(Error::InvalidInput(
                "a fake hotkey subscription already exists".into(),
            ));
        }
        let issues = lock(&self.registration_issues).clone();
        let state = Arc::new(Mutex::new((
            effective_bindings(bindings, &issues),
            false,
            on_event,
        )));
        *active = Arc::downgrade(&state);
        lock(&self.calls).push(HotkeyCall::Started(bindings));
        Ok((
            Box::new(FakeHotkeySubscription {
                desktop_shortcuts: self.desktop_shortcuts.clone(),
                state,
                calls: self.calls.clone(),
                issues: issues.clone(),
                refuse: self.refuse.clone(),
            }),
            HotkeyRegistrationReport { failed: issues },
        ))
    }
}

/// Records each cue instead of playing it. Cues finish at once unless
/// `hold` is set; then they finish on [`FakeCuePlayer::finish`].
#[derive(Default)]
pub struct FakeCuePlayer {
    pub unavailable: std::sync::atomic::AtomicBool,
    pub hold: std::sync::atomic::AtomicBool,
    plays: Mutex<Vec<(usize, u32)>>,
    pending: Mutex<Vec<CueFinished>>,
}

impl FakeCuePlayer {
    /// Sample count and rate of each cue played so far.
    pub fn plays(&self) -> Vec<(usize, u32)> {
        lock(&self.plays).clone()
    }

    /// Finishes every held cue.
    pub fn finish(&self) {
        for done in std::mem::take(&mut *lock(&self.pending)) {
            done.finished();
        }
    }
}

impl CuePlayer for FakeCuePlayer {
    fn play(&self, samples: Arc<[f32]>, sample_rate: u32) -> Result<CueDone> {
        if self.unavailable.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::Unsupported("no sound output".into()));
        }
        lock(&self.plays).push((samples.len(), sample_rate));
        let (done, finished) = cue_signal();
        if self.hold.load(std::sync::atomic::Ordering::Relaxed) {
            lock(&self.pending).push(done);
        } else {
            done.finished();
        }
        Ok(finished)
    }
}

pub struct FakeDelivery {
    pub text: String,
    pub options: DeliveryOptions,
    pub outcome: DeliveryOutcome,
    pub enter_sent: bool,
}

pub struct FakeDictationOutput {
    pub target: Mutex<TargetApp>,
    /// A one-shot focus change between paste and delayed Return.
    pub before_enter: Mutex<Option<TargetApp>>,
    /// While set, finding the app in front fails.
    pub capture_fails: std::sync::atomic::AtomicBool,
    /// Simulate a clipboard write error even when paste is disabled.
    pub deliver_fails: std::sync::atomic::AtomicBool,
    /// Choose a platform-specific reason for falling back to the clipboard.
    pub paste_failure: Mutex<Option<CopyReason>>,
    deliveries: Mutex<Vec<FakeDelivery>>,
}

impl FakeDictationOutput {
    pub fn new(target: TargetApp) -> Self {
        Self {
            target: Mutex::new(target),
            before_enter: Mutex::default(),
            capture_fails: std::sync::atomic::AtomicBool::new(false),
            deliver_fails: std::sync::atomic::AtomicBool::new(false),
            paste_failure: Mutex::default(),
            deliveries: Mutex::default(),
        }
    }

    pub fn take_deliveries(&self) -> Vec<FakeDelivery> {
        std::mem::take(&mut *lock(&self.deliveries))
    }
}

impl DictationOutput for FakeDictationOutput {
    fn capture_target(&self) -> Result<TargetApp> {
        if self
            .capture_fails
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Err(Error::Unsupported("no app in front".into()));
        }
        Ok(lock(&self.target).clone())
    }

    fn is_secure_input(&self) -> Result<bool> {
        Ok(lock(&self.target).secure_input)
    }

    fn deliver(&self, text: &str, opts: &DeliveryOptions) -> Result<DeliveryOutcome> {
        if self.deliver_fails.load(Ordering::Relaxed) {
            return Err(Error::Unsupported("clipboard unavailable".into()));
        }
        let check = || {
            let target = lock(&self.target);
            let observed = target.secure_input || !self.capture_fails.load(Ordering::Relaxed);
            opts.check_focus(observed.then_some(&target), *lock(&self.paste_failure))
        };
        let outcome = check().err().unwrap_or(DeliveryOutcome::Pasted);
        let enter_sent = opts.press_enter && outcome == DeliveryOutcome::Pasted && {
            if let Some(next) = lock(&self.before_enter).take() {
                *lock(&self.target) = next;
            }
            check().is_ok()
        };
        lock(&self.deliveries).push(FakeDelivery {
            text: text.into(),
            options: opts.clone(),
            outcome,
            enter_sent,
        });
        Ok(outcome)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioMuteCall {
    Mute(PathBuf),
    Restore(PathBuf),
    Recover(PathBuf),
}

/// Models device state and crash markers in memory, with one entry per path.
#[derive(Default)]
pub struct FakeSystemAudioMuter {
    pub unsupported: std::sync::atomic::AtomicBool,
    pub output_disconnected: std::sync::atomic::AtomicBool,
    state: Mutex<FakeMuteState>,
}

#[derive(Default)]
struct FakeMuteState {
    muted: bool,
    markers: HashSet<PathBuf>,
    calls: Vec<AudioMuteCall>,
}

impl FakeSystemAudioMuter {
    pub fn set_muted(&self, muted: bool) {
        lock(&self.state).muted = muted;
    }

    pub fn muted(&self) -> bool {
        lock(&self.state).muted
    }

    pub fn calls(&self) -> Vec<AudioMuteCall> {
        lock(&self.state).calls.clone()
    }
}

impl SystemAudioMuter for FakeSystemAudioMuter {
    fn mute_for_dictation(&self, path: &Path) -> Result<MuteOutcome> {
        let mut state = lock(&self.state);
        state.calls.push(AudioMuteCall::Mute(path.into()));
        if self.unsupported.load(Ordering::SeqCst) {
            return Ok(MuteOutcome::Unsupported);
        }
        if state.markers.contains(path) {
            return Err(Error::AlreadyExists(
                "a dictation mute crash marker is awaiting recovery".into(),
            ));
        }
        if state.muted {
            return Ok(MuteOutcome::AlreadyMuted);
        }
        state.markers.insert(path.into());
        state.muted = true;
        Ok(MuteOutcome::Muted)
    }

    fn restore(&self, path: &Path) -> Result<()> {
        let mut state = lock(&self.state);
        state.calls.push(AudioMuteCall::Restore(path.into()));
        if self.output_disconnected.load(Ordering::SeqCst) && state.markers.contains(path) {
            return Err(Error::Service {
                code: "dictation_mute_recovery_pending",
                message: "System audio unmute is still pending until the muted output reconnects."
                    .into(),
            });
        }
        if state.markers.remove(path) {
            state.muted = false;
        }
        Ok(())
    }

    fn recover_from_crash_marker(&self, path: &Path) -> Result<bool> {
        let mut state = lock(&self.state);
        state.calls.push(AudioMuteCall::Recover(path.into()));
        if self.output_disconnected.load(Ordering::SeqCst) {
            return Ok(false);
        }
        let had_marker = state.markers.remove(path);
        if had_marker {
            state.muted = false;
        }
        Ok(had_marker)
    }
}

/// What [`FakeRecordingOverlay`] was asked to do, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayCall {
    PresentNew,
    PresentExisting,
    PresentDictation(crate::DictationOverlayPlacement),
    RepositionDictation(crate::DictationOverlayPlacement),
    SetCaptureExcluded(bool),
    FocusForUserRequest,
    ReturnUserFocus,
    /// A presence was dropped (its panel went away).
    Released,
}

/// Records presentations without touching any window; `capability` says
/// which branch the app takes. `fail_new` / `fail_existing` make the
/// matching presentation fail (after recording the call), as a native
/// adapter that cannot configure the panel would.
pub struct FakeRecordingOverlay {
    pub capability: crate::overlay::OverlayCapability,
    pub calls: Arc<Mutex<Vec<OverlayCall>>>,
    /// The placement each new panel was presented with, in order.
    pub placements: Arc<Mutex<Vec<crate::overlay::OverlayPlacement>>>,
    pub fail_new: std::sync::atomic::AtomicBool,
    pub fail_existing: std::sync::atomic::AtomicBool,
    pub standard_presentations: AtomicUsize,
    pub fail_standard: std::sync::atomic::AtomicBool,
    pub capture_exclusion: std::sync::atomic::AtomicBool,
    pub fail_capture_exclusion: std::sync::atomic::AtomicBool,
    pub notch: Mutex<Option<crate::NotchGeometry>>,
    pub beside_main_window: std::sync::atomic::AtomicBool,
}

impl FakeRecordingOverlay {
    pub fn new(capability: crate::overlay::OverlayCapability) -> Self {
        Self {
            capability,
            calls: Arc::default(),
            placements: Arc::default(),
            fail_new: false.into(),
            fail_existing: false.into(),
            standard_presentations: 0.into(),
            fail_standard: false.into(),
            capture_exclusion: false.into(),
            fail_capture_exclusion: false.into(),
            notch: Mutex::default(),
            beside_main_window: false.into(),
        }
    }

    pub fn calls(&self) -> Vec<OverlayCall> {
        lock(&self.calls).clone()
    }

    pub fn placements(&self) -> Vec<crate::overlay::OverlayPlacement> {
        lock(&self.placements).clone()
    }
}

fn injected(flag: &std::sync::atomic::AtomicBool) -> Result<()> {
    if flag.load(Ordering::SeqCst) {
        Err(Error::Unsupported("injected overlay failure".into()))
    } else {
        Ok(())
    }
}

struct FakePresence(Arc<Mutex<Vec<OverlayCall>>>);
impl crate::overlay::OverlayPresence for FakePresence {}
impl Drop for FakePresence {
    fn drop(&mut self) {
        lock(&self.0).push(OverlayCall::Released);
    }
}

impl crate::overlay::RecordingOverlay for FakeRecordingOverlay {
    fn capability(&self) -> crate::overlay::OverlayCapability {
        self.capability
    }

    fn present_new(
        &self,
        window: &dyn raw_window_handle::HasWindowHandle,
        placement: crate::overlay::OverlayPlacement,
    ) -> Result<Box<dyn crate::overlay::OverlayPresence>> {
        if self.capability == crate::overlay::OverlayCapability::Standard {
            return crate::overlay::StandardOverlay.present_new(window, placement);
        }
        lock(&self.calls).push(OverlayCall::PresentNew);
        lock(&self.placements).push(placement);
        injected(&self.fail_new)?;
        Ok(Box::new(FakePresence(self.calls.clone())))
    }

    fn present_existing(&self, window: &dyn raw_window_handle::HasWindowHandle) -> Result<()> {
        if self.capability == crate::overlay::OverlayCapability::Standard {
            return crate::overlay::StandardOverlay.present_existing(window);
        }
        lock(&self.calls).push(OverlayCall::PresentExisting);
        injected(&self.fail_existing)
    }

    fn present_standard(&self, _window: &dyn raw_window_handle::HasWindowHandle) -> Result<()> {
        self.standard_presentations.fetch_add(1, Ordering::SeqCst);
        injected(&self.fail_standard)
    }

    fn default_frame(
        &self,
        visible: crate::overlay::OverlayRect,
        default: crate::overlay::OverlayRect,
        main: Option<crate::overlay::OverlayRect>,
        min_width: f64,
    ) -> crate::overlay::OverlayRect {
        if self.beside_main_window.load(Ordering::SeqCst) {
            crate::overlay::beside_main_window(visible, default, main, min_width)
        } else {
            default
        }
    }

    fn notch_geometry_at_pointer(&self) -> Option<crate::NotchGeometry> {
        *lock(&self.notch)
    }

    fn present_dictation_popup(
        &self,
        window: &dyn raw_window_handle::HasWindowHandle,
        placement: crate::DictationOverlayPlacement,
    ) -> Result<Box<dyn crate::overlay::OverlayPresence>> {
        if self.capability != crate::overlay::OverlayCapability::NonactivatingPanel {
            return crate::overlay::StandardOverlay.present_dictation_popup(window, placement);
        }
        lock(&self.calls).push(OverlayCall::PresentDictation(placement));
        injected(&self.fail_new)?;
        Ok(Box::new(FakePresence(self.calls.clone())))
    }

    fn reposition_dictation_popup(
        &self,
        window: &dyn raw_window_handle::HasWindowHandle,
        placement: crate::DictationOverlayPlacement,
    ) -> Result<()> {
        if self.capability != crate::overlay::OverlayCapability::NonactivatingPanel {
            return crate::overlay::StandardOverlay.reposition_dictation_popup(window, placement);
        }
        lock(&self.calls).push(OverlayCall::RepositionDictation(placement));
        injected(&self.fail_existing)
    }

    fn capture_exclusion_supported(&self) -> bool {
        self.capture_exclusion.load(Ordering::SeqCst)
    }

    fn set_capture_excluded(
        &self,
        _window: &dyn raw_window_handle::HasWindowHandle,
        excluded: bool,
    ) -> Result<crate::overlay::CaptureExclusion> {
        if !self.capture_exclusion_supported() {
            return Ok(crate::overlay::CaptureExclusion::Unsupported);
        }
        lock(&self.calls).push(OverlayCall::SetCaptureExcluded(excluded));
        injected(&self.fail_capture_exclusion)?;
        Ok(crate::overlay::CaptureExclusion::Applied)
    }

    fn focus_for_user_request(
        &self,
        _window: &dyn raw_window_handle::HasWindowHandle,
    ) -> Result<crate::overlay::OverlayFocus> {
        if self.capability == crate::overlay::OverlayCapability::NonactivatingPanel {
            lock(&self.calls).push(OverlayCall::FocusForUserRequest);
            Ok(crate::overlay::OverlayFocus::Native)
        } else {
            Ok(crate::overlay::OverlayFocus::ActivateWindow)
        }
    }

    fn return_user_focus(&self, _window: &dyn raw_window_handle::HasWindowHandle) -> Result<bool> {
        if self.capability != crate::overlay::OverlayCapability::NonactivatingPanel {
            return Ok(false);
        }
        lock(&self.calls).push(OverlayCall::ReturnUserFocus);
        Ok(true)
    }
}

std::thread_local! {
    static DIALOG_BUTTON_ORDER: std::cell::Cell<Option<crate::DialogButtonOrder>> =
        const { std::cell::Cell::new(None) };
}

/// Active thread-local [`crate::DialogButtonOrder`] override set by
/// [`FakeDialogButtonOrder`], if any.
pub fn dialog_button_order_override() -> Option<crate::DialogButtonOrder> {
    DIALOG_BUTTON_ORDER.with(std::cell::Cell::get)
}

/// Scoped fake for `NativePlatform::dialog_button_order` (SYS-151): overrides
/// the button order on the current thread until dropped, restoring the
/// previous override.
#[derive(Debug)]
pub struct FakeDialogButtonOrder {
    order: crate::DialogButtonOrder,
    previous: Option<crate::DialogButtonOrder>,
    _thread_bound: PhantomData<Rc<()>>,
}

impl FakeDialogButtonOrder {
    pub fn new(order: crate::DialogButtonOrder) -> Self {
        let previous = DIALOG_BUTTON_ORDER.with(|cell| cell.replace(Some(order)));
        Self {
            order,
            previous,
            _thread_bound: PhantomData,
        }
    }

    pub fn order(&self) -> crate::DialogButtonOrder {
        self.order
    }
}

impl Drop for FakeDialogButtonOrder {
    fn drop(&mut self) {
        DIALOG_BUTTON_ORDER.with(|cell| cell.set(self.previous));
    }
}

type DisplayChangeCallback = Arc<dyn Fn() + Send + Sync>;

struct FakeDisplaySubscription {
    listeners: Arc<Mutex<Vec<(u64, DisplayChangeCallback)>>>,
    id: u64,
}

impl crate::DisplaySubscription for FakeDisplaySubscription {}

impl Drop for FakeDisplaySubscription {
    fn drop(&mut self) {
        lock(&self.listeners).retain(|(id, _)| *id != self.id);
    }
}

/// Fake [`crate::DisplayAccessibility`] (ACC-32): the settings a test sets,
/// shared between clones, with a count of reads.
#[derive(Clone, Default)]
pub struct FakeDisplayAccessibility {
    state: Arc<Mutex<crate::DisplayPreferences>>,
    reads: Arc<AtomicUsize>,
    push_enabled: bool,
    next_listener_id: Arc<std::sync::atomic::AtomicU64>,
    listeners: Arc<Mutex<Vec<(u64, DisplayChangeCallback)>>>,
}

impl std::fmt::Debug for FakeDisplayAccessibility {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeDisplayAccessibility")
            .field("push_enabled", &self.push_enabled)
            .field("reads", &self.reads())
            .finish()
    }
}

impl FakeDisplayAccessibility {
    pub fn new(preferences: crate::DisplayPreferences) -> Self {
        let fake = Self::default();
        fake.set(preferences);
        fake
    }

    /// Enables push-change subscriptions on this fake (mirroring macOS's
    /// notification observer) so tests can verify event-driven updates with
    /// zero timer polling.
    pub fn with_push_notifications(mut self) -> Self {
        self.push_enabled = true;
        self
    }

    /// Changes what the next read returns, as a system setting change would,
    /// and notifies any active push subscribers.
    pub fn set(&self, preferences: crate::DisplayPreferences) {
        *lock(&self.state) = preferences;
        let callbacks: Vec<DisplayChangeCallback> = lock(&self.listeners)
            .iter()
            .map(|(_, cb)| Arc::clone(cb))
            .collect();
        for cb in callbacks {
            cb();
        }
    }

    /// How many times the settings were read.
    pub fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

impl crate::DisplayAccessibility for FakeDisplayAccessibility {
    fn subscribe_changes(
        &self,
        on_change: Box<dyn Fn() + Send + Sync>,
    ) -> Option<Box<dyn crate::DisplaySubscription>> {
        if !self.push_enabled {
            return None;
        }
        let id = self.next_listener_id.fetch_add(1, Ordering::Relaxed);
        lock(&self.listeners).push((id, Arc::from(on_change)));
        Some(Box::new(FakeDisplaySubscription {
            listeners: Arc::clone(&self.listeners),
            id,
        }))
    }

    fn increase_contrast(&self) -> bool {
        self.preferences().increase_contrast
    }
    fn reduce_transparency(&self) -> bool {
        self.preferences().reduce_transparency
    }
    fn forced_colors(&self) -> bool {
        self.preferences().forced_colors
    }
    fn accent(&self, dark: bool) -> Option<u32> {
        self.preferences().accent(dark)
    }
    fn preferences(&self) -> crate::DisplayPreferences {
        self.reads.fetch_add(1, Ordering::SeqCst);
        *lock(&self.state)
    }
}

std::thread_local! {
    static STATUS_ICON_PLACE: std::cell::Cell<Option<crate::StatusIconPlace>> =
        const { std::cell::Cell::new(None) };
}

/// Active thread-local [`crate::StatusIconPlace`] override set by
/// [`FakeStatusIconPlace`], if any.
pub fn status_icon_place_override() -> Option<crate::StatusIconPlace> {
    STATUS_ICON_PLACE.with(std::cell::Cell::get)
}

/// Scoped fake for `NativePlatform::status_icon_place` (SHL-14): overrides
/// where the status icon lives on the current thread until dropped,
/// restoring the previous override.
#[derive(Debug)]
pub struct FakeStatusIconPlace {
    previous: Option<crate::StatusIconPlace>,
    _thread_bound: PhantomData<Rc<()>>,
}

impl FakeStatusIconPlace {
    pub fn new(place: crate::StatusIconPlace) -> Self {
        let previous = STATUS_ICON_PLACE.with(|cell| cell.replace(Some(place)));
        Self {
            previous,
            _thread_bound: PhantomData,
        }
    }
}

impl Drop for FakeStatusIconPlace {
    fn drop(&mut self) {
        STATUS_ICON_PLACE.with(|cell| cell.set(self.previous));
    }
}

#[derive(Default)]
struct FakeChannelState {
    listener: Option<crate::HandoffSender>,
    sent: Vec<crate::HandoffRequest>,
    fail_sends: bool,
}

/// In-memory [`crate::InstanceChannel`]: clones share one channel, so a
/// test's "second launch" reaches the "running app" that listens on it.
/// `send` waits for the app's answer like the real channel, so call it off
/// the UI loop (a thread) while the loop runs.
#[derive(Clone, Default)]
pub struct FakeInstanceChannel {
    state: Arc<Mutex<FakeChannelState>>,
}

impl FakeInstanceChannel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every request sent, delivered or not.
    pub fn sent(&self) -> Vec<crate::HandoffRequest> {
        lock(&self.state).sent.clone()
    }

    /// Makes every later send fail before it reaches the app, as a
    /// channel the second launch can't open would.
    pub fn fail_sends(&self, fail: bool) {
        lock(&self.state).fail_sends = fail;
    }

    pub fn is_listening(&self) -> bool {
        lock(&self.state).listener.is_some()
    }

    /// Hands `request` to the listening app without waiting for its
    /// answer, as a second launch's arrives; the answer comes on the
    /// returned receiver. For tests that drive the app's loop on the same
    /// thread.
    pub fn deliver(
        &self,
        request: crate::HandoffRequest,
    ) -> Result<std::sync::mpsc::Receiver<&'static str>> {
        let mut state = lock(&self.state);
        state.sent.push(request);
        let sender = state
            .listener
            .clone()
            .ok_or_else(|| Error::NotFound("no running BroScribe listens".into()))?;
        let (handoff, answered) = crate::Handoff::new(request);
        sender
            .unbounded_send(handoff)
            .map_err(|_| Error::NotFound("the running BroScribe stopped listening".into()))?;
        Ok(answered)
    }
}

struct FakeHandoffListener {
    state: Arc<Mutex<FakeChannelState>>,
}

impl crate::HandoffListener for FakeHandoffListener {}

impl Drop for FakeHandoffListener {
    fn drop(&mut self) {
        lock(&self.state).listener = None;
    }
}

impl crate::InstanceChannel for FakeInstanceChannel {
    fn listen(&self, sender: crate::HandoffSender) -> Result<Box<dyn crate::HandoffListener>> {
        let mut state = lock(&self.state);
        if state.listener.is_some() {
            return Err(Error::AlreadyExists("another app listens here".into()));
        }
        state.listener = Some(sender);
        Ok(Box::new(FakeHandoffListener {
            state: self.state.clone(),
        }))
    }

    fn request(&self, request: crate::HandoffRequest, timeout: Duration) -> Result<String> {
        let sender = {
            let mut state = lock(&self.state);
            state.sent.push(request);
            if state.fail_sends {
                return Err(Error::Unsupported("injected handoff failure".into()));
            }
            state.listener.clone()
        };
        let sender =
            sender.ok_or_else(|| Error::NotFound("no running BroScribe listens".into()))?;
        Ok(crate::shell::answer_request(&request.word(), &sender, timeout).to_owned())
    }
}

/// What [`FakeActivation`] was asked to do, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivationCall {
    Policy(crate::ActivationPolicy),
    Activate,
}

/// Records activation policy changes and activations instead of making
/// them (SHL-15).
#[derive(Default)]
pub struct FakeActivation {
    calls: Mutex<Vec<ActivationCall>>,
}

impl FakeActivation {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn calls(&self) -> Vec<ActivationCall> {
        lock(&self.calls).clone()
    }

    /// The policy changes alone, in order.
    pub fn policies(&self) -> Vec<crate::ActivationPolicy> {
        lock(&self.calls)
            .iter()
            .filter_map(|call| match call {
                ActivationCall::Policy(policy) => Some(*policy),
                ActivationCall::Activate => None,
            })
            .collect()
    }

    pub fn clear(&self) {
        lock(&self.calls).clear();
    }
}

impl<Cx: ?Sized> crate::AppActivation<Cx> for FakeActivation {
    fn set_activation_policy(&self, policy: crate::ActivationPolicy, _cx: &mut Cx) {
        lock(&self.calls).push(ActivationCall::Policy(policy));
    }

    fn activate(&self, _cx: &mut Cx) {
        lock(&self.calls).push(ActivationCall::Activate);
    }
}

/// Directory links kept in memory (any OS). A path with no fake link reads
/// from the real file system, so real folders and files sit beside fake
/// links; [`Self::failing`] refuses every new link (copy fallback), and
/// [`Self::with_link`] seeds a link someone else made.
#[derive(Default)]
pub struct FakeDirLink {
    links: Mutex<HashMap<PathBuf, PathBuf>>,
    fail_create: bool,
}

impl FakeDirLink {
    /// Every `create_dir_link` fails as on a file system without links.
    pub fn failing() -> Self {
        Self {
            fail_create: true,
            ..Self::default()
        }
    }

    pub fn with_link(self, link: impl Into<PathBuf>, target: impl Into<PathBuf>) -> Self {
        lock(&self.links).insert(link.into(), target.into());
        self
    }

    /// The fake links, link to target.
    pub fn links(&self) -> HashMap<PathBuf, PathBuf> {
        lock(&self.links).clone()
    }
}

impl crate::DirLink for FakeDirLink {
    fn inspect(&self, path: &Path) -> Result<crate::DirEntryKind> {
        match lock(&self.links).get(path) {
            Some(target) => Ok(crate::DirEntryKind::Link {
                target: target.clone(),
            }),
            None => crate::links::inspect_entry(path),
        }
    }

    fn create_dir_link(&self, link: &Path, target: &Path) -> Result<()> {
        if self.fail_create {
            return Err(Error::Unsupported(format!(
                "synthetic: links are not supported at {}",
                link.display()
            )));
        }
        if self.inspect(link)? != crate::DirEntryKind::Missing {
            return Err(Error::AlreadyExists(link.display().to_string()));
        }
        lock(&self.links).insert(link.to_path_buf(), target.to_path_buf());
        Ok(())
    }

    fn remove_dir_link(&self, link: &Path) -> Result<()> {
        lock(&self.links)
            .remove(link)
            .map(drop)
            .ok_or_else(|| crate::links::not_a_link(link))
    }
}

/// Test double: returns whatever `devices` holds.
#[derive(Default)]
pub struct FakeDeviceInfo {
    pub devices: Mutex<Vec<DeviceDetails>>,
    pub permissions: Mutex<std::collections::BTreeMap<String, String>>,
}

impl FakeDeviceInfo {
    pub fn new(devices: Vec<DeviceDetails>) -> Self {
        Self {
            devices: Mutex::new(devices),
            permissions: Mutex::new(std::collections::BTreeMap::new()),
        }
    }

    /// Replaces the device list (e.g. to simulate plugging in headphones).
    pub fn set(&self, devices: Vec<DeviceDetails>) {
        *lock(&self.devices) = devices;
    }

    /// A device with the given role flags and otherwise plain values.
    pub fn device(
        id: &str,
        transport: DeviceTransport,
        input: bool,
        output: bool,
    ) -> DeviceDetails {
        DeviceDetails {
            id: id.into(),
            name: id.into(),
            manufacturer: String::new(),
            transport,
            output_data_source: None,
            input_data_source: None,
            nominal_rate: 48_000,
            available_rates: vec![48_000],
            input_channels: u32::from(input),
            output_channels: if output { 2 } else { 0 },
            is_default_input: input,
            is_default_output: output,
        }
    }
}

impl DeviceInfo for FakeDeviceInfo {
    fn devices(&self) -> Result<Vec<DeviceDetails>> {
        Ok(lock(&self.devices).clone())
    }

    fn permission_status(&self, permission: &str) -> Result<String> {
        Ok(lock(&self.permissions)
            .get(permission)
            .cloned()
            .unwrap_or_else(|| "not_determined".into()))
    }

    fn request_permission(&self, permission: &str) -> Result<String> {
        lock(&self.permissions).insert(permission.into(), "granted".into());
        Ok("granted".into())
    }
}

/// Test encoder: writes the tracks losslessly as JSON; read them back with
/// [`FakeEncodedDecoder`]. Every call is also recorded in `calls`.
#[derive(Default)]
pub struct FakeEncoder {
    /// Titles of each `encode` call.
    pub calls: Arc<Mutex<Vec<Vec<String>>>>,
}

impl AudioEncoder for FakeEncoder {
    fn name(&self) -> &str {
        "fake"
    }

    fn extension(&self) -> &str {
        "json"
    }

    fn encode(
        &self,
        out: &Path,
        settings: &EncodeSettings,
        tracks: &mut [EncoderTrack<'_>],
    ) -> Result<Vec<EncodedTrack>> {
        if out.exists() {
            return Err(Error::AlreadyExists(out.display().to_string()));
        }
        let mut encoded = Vec::new();
        let mut json_tracks = Vec::new();
        let mut buf = vec![0.0f32; 4096];
        for track in tracks.iter_mut() {
            let mut samples = Vec::new();
            loop {
                let n = track.source.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                samples.extend_from_slice(&buf[..n]);
            }
            encoded.push(EncodedTrack {
                title: track.title.to_string(),
                frames: samples.len() as u64,
            });
            json_tracks.push(json!({ "title": track.title, "samples": samples }));
        }
        let doc = json!({ "sample_rate": settings.sample_rate, "tracks": json_tracks });
        std::fs::write(out, doc.to_string()).map_err(|e| Error::io_at(out, e))?;
        lock(&self.calls).push(encoded.iter().map(|t| t.title.clone()).collect());
        Ok(encoded)
    }
}

/// Reads files written by [`FakeEncoder`], one audio track per encoded track.
#[derive(Default)]
pub struct FakeEncodedDecoder;

impl FakeEncodedDecoder {
    fn load(path: &Path) -> Result<(u32, Vec<Vec<f32>>)> {
        let text = std::fs::read_to_string(path).map_err(|e| Error::io_at(path, e))?;
        let doc: Value = serde_json::from_str(&text)
            .map_err(|e| Error::Decode(format!("{}: {e}", path.display())))?;
        let rate = doc["sample_rate"].as_u64().unwrap_or(0) as u32;
        let tracks = doc["tracks"]
            .as_array()
            .map(|tracks| {
                tracks
                    .iter()
                    .map(|t| {
                        t["samples"]
                            .as_array()
                            .map(|s| s.iter().map(|v| v.as_f64().unwrap_or(0.0) as f32).collect())
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok((rate, tracks))
    }

    fn info(rate: u32, tracks: &[Vec<f32>], index: usize) -> MediaInfo {
        MediaInfo {
            sample_rate: rate,
            channels: 1,
            duration_s: tracks
                .get(index)
                .map(|t| t.len() as f64 / f64::from(rate.max(1))),
            created_at: None,
            audio_tracks: tracks.len() as u32,
            container: "json".into(),
            tracks: (0..tracks.len())
                .map(|index| crate::TrackInfo {
                    index,
                    channels: 1,
                    sample_rate: rate,
                    ..Default::default()
                })
                .collect(),
        }
    }
}

impl MediaDecoder for FakeEncodedDecoder {
    fn name(&self) -> &str {
        "fake-encoded"
    }

    fn probe(&self, path: &Path) -> Result<MediaInfo> {
        let (rate, tracks) = Self::load(path)?;
        Ok(Self::info(rate, &tracks, 0))
    }

    fn decode(&self, path: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
        self.decode_track(path, 0, sink)
    }

    fn decode_track(&self, path: &Path, index: usize, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
        let (rate, tracks) = Self::load(path)?;
        let track = tracks
            .get(index)
            .ok_or_else(|| Error::Decode(format!("{}: no audio track {index}", path.display())))?;
        sink.format(rate)?;
        sink.samples(track)?;
        Ok(Self::info(rate, &tracks, index))
    }
}

/// Test double for [`ResourceUsage`]: returns a fixed value, or an error
/// when `usage` is `None` (platform cannot measure).
#[derive(Clone, Copy, Debug, Default)]
pub struct FakeResourceUsage {
    pub usage: Option<ProcessUsage>,
}

impl ResourceUsage for FakeResourceUsage {
    fn self_usage(&self) -> Result<ProcessUsage> {
        self.usage
            .ok_or_else(|| Error::Unsupported("resource usage is not measured here".into()))
    }
}

/// Who asked for which class, in call order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PriorityCall {
    Thread(PriorityClass),
    Process(PriorityClass),
}

/// Records calls; changes nothing.
#[derive(Default)]
pub struct FakeProcessPriority {
    pub calls: Mutex<Vec<PriorityCall>>,
}

impl FakeProcessPriority {
    pub fn calls(&self) -> Vec<PriorityCall> {
        lock(&self.calls).clone()
    }

    fn record(&self, call: PriorityCall) {
        lock(&self.calls).push(call);
    }
}

impl ProcessPriority for FakeProcessPriority {
    fn set_current_thread(&self, class: PriorityClass) -> Result<()> {
        self.record(PriorityCall::Thread(class));
        Ok(())
    }

    fn set_current_process(&self, class: PriorityClass) -> Result<()> {
        self.record(PriorityCall::Process(class));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use raw_window_handle::{HandleError, HasWindowHandle, WindowHandle};

    struct NoHandle;
    impl HasWindowHandle for NoHandle {
        fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
            Err(HandleError::Unavailable)
        }
    }

    #[test]
    fn fake_hotkeys_follow_bindings_and_only_cancel_while_active() {
        use super::*;

        let monitor = FakeGlobalHotkeyMonitor {
            permissions: HotkeyPermissions {
                accessibility: PermissionState::Denied,
                input_monitoring: PermissionState::Allowed,
            },
            ..Default::default()
        };
        let issue = HotkeyRegistrationIssue {
            kind: HotkeyKind::Toggle,
            already_in_use: true,
            permission_missing: false,
            message: "taken".into(),
        };
        *lock(&monitor.registration_issues) = vec![issue.clone()];
        let actions = Arc::new(Mutex::new(Vec::new()));
        let received = actions.clone();
        let initial = HotkeyBindings {
            hold: Some(parse_hotkey("Fn").unwrap()),
            ..Default::default()
        };
        let (subscription, report) = monitor
            .start(
                initial,
                Arc::new(move |action| lock(&received).push(action)),
            )
            .unwrap();
        assert_eq!(report.failed, std::slice::from_ref(&issue));
        assert_eq!(monitor.permissions(), monitor.permissions);
        assert!(!monitor.emit(HotkeyAction::Cancel));
        assert!(!monitor.emit(HotkeyAction::Toggle));
        assert!(monitor.emit(HotkeyAction::HoldDown));
        subscription.set_cancel_active(true).unwrap();
        assert!(monitor.emit(HotkeyAction::Cancel));
        subscription.set_cancel_active(false).unwrap();
        assert!(!monitor.emit(HotkeyAction::Cancel));
        let changed = HotkeyBindings {
            toggle: Some(parse_hotkey("Option+Space").unwrap()),
            ai: Some(parse_hotkey("Ctrl+Option+Space").unwrap()),
            ..Default::default()
        };
        let update_report = subscription.set_bindings(changed).unwrap();
        assert_eq!(update_report.failed, [issue]);
        assert!(!monitor.emit(HotkeyAction::HoldUp));
        assert!(!monitor.emit(HotkeyAction::Toggle));
        assert!(monitor.emit(HotkeyAction::AiToggle));
        drop(subscription);
        assert!(!monitor.emit(HotkeyAction::AiToggle));
        assert_eq!(
            *lock(&actions),
            [
                HotkeyAction::HoldDown,
                HotkeyAction::Cancel,
                HotkeyAction::AiToggle
            ]
        );
        assert_eq!(
            monitor.calls(),
            [
                HotkeyCall::Started(initial),
                HotkeyCall::CancelActive(true),
                HotkeyCall::CancelActive(false),
                HotkeyCall::BindingsChanged(changed),
                HotkeyCall::Released,
            ]
        );
    }

    #[test]
    fn fake_dictation_delivery_models_focus_permission_and_secure_field_changes() {
        use super::*;

        let output = FakeDictationOutput::new(TargetApp {
            pid: 3,
            bundle_id: None,
            window_id: Some(101),
            control: Some(FocusedControl::new(1_u32)),
            app_name: "Test Editor".into(),
            secure_input: false,
        });
        let mut opts = DeliveryOptions {
            paste: true,
            press_enter: true,
            expected_target: Some(output.capture_target().unwrap()),
            ..Default::default()
        };
        assert_eq!(
            output.deliver("sample", &opts).unwrap(),
            DeliveryOutcome::Pasted
        );
        output.capture_fails.store(true, Ordering::Relaxed);
        assert_eq!(
            output.deliver("sample", &opts).unwrap(),
            DeliveryOutcome::Copied(CopyReason::PasteUnavailable)
        );
        output.capture_fails.store(false, Ordering::Relaxed);
        let mut unknown = opts.clone();
        unknown.expected_target.as_mut().unwrap().window_id = None;
        assert_eq!(
            output.deliver("sample", &unknown).unwrap(),
            DeliveryOutcome::Copied(CopyReason::PasteUnavailable)
        );
        *lock(&output.paste_failure) = Some(CopyReason::PermissionMissing);
        assert_eq!(
            output.deliver("sample", &opts).unwrap(),
            DeliveryOutcome::Copied(CopyReason::PermissionMissing)
        );
        lock(&output.target).window_id = Some(202);
        assert_eq!(
            output.deliver("sample", &opts).unwrap(),
            DeliveryOutcome::Copied(CopyReason::TargetChanged)
        );
        let copy_only = DeliveryOptions {
            paste: false,
            expected_target: opts.expected_target.clone(),
            ..Default::default()
        };
        assert_eq!(
            output.deliver("sample", &copy_only).unwrap(),
            DeliveryOutcome::Copied(CopyReason::CopyOnlyMode)
        );
        lock(&output.target).secure_input = true;
        assert!(output.is_secure_input().unwrap());
        assert_eq!(
            output.deliver("sample", &opts).unwrap(),
            DeliveryOutcome::SavedOnlySecureField
        );
        lock(&output.target).secure_input = false;
        opts.expected_target.as_mut().unwrap().secure_input = true;
        assert_eq!(
            output.deliver("sample", &opts).unwrap(),
            DeliveryOutcome::SavedOnlySecureField
        );
        let deliveries = output.take_deliveries();
        assert!(deliveries[0].enter_sent);
        assert!(deliveries[1..].iter().all(|d| !d.enter_sent));
    }

    #[test]
    fn fake_dictation_rechecks_the_original_control_for_each_key() {
        use super::*;

        let original = TargetApp {
            pid: 3,
            bundle_id: None,
            window_id: Some(101),
            control: Some(FocusedControl::new(1_u32)),
            app_name: "Test Editor".into(),
            secure_input: false,
        };
        let opts = DeliveryOptions {
            paste: true,
            press_enter: true,
            expected_target: Some(original.clone()),
            ..Default::default()
        };
        use DeliveryOutcome::{Copied, SavedOnlySecureField};
        let mut other_field = original.clone();
        other_field.control = Some(FocusedControl::new(2_u32));
        let mut unidentified = original.clone();
        unidentified.control = None;
        let mut other_app = original.clone();
        other_app.pid = 4;
        other_app.window_id = None;
        let mut password = original.clone();
        password.secure_input = true;
        for (next, fallback) in [
            (other_field, Copied(CopyReason::TargetChanged)),
            (unidentified, Copied(CopyReason::PasteUnavailable)),
            (other_app, Copied(CopyReason::TargetChanged)),
            (password, SavedOnlySecureField),
        ] {
            let output = FakeDictationOutput::new(original.clone());
            *lock(&output.before_enter) = Some(next);
            assert_eq!(
                output.deliver("first", &opts).unwrap(),
                DeliveryOutcome::Pasted
            );
            assert_eq!(output.deliver("second", &opts).unwrap(), fallback);
            assert!(output.take_deliveries().iter().all(|d| !d.enter_sent));
        }
    }

    #[test]
    fn fake_mute_restores_only_when_it_owned_the_mute_and_recovers_once() {
        use super::*;

        let muter = FakeSystemAudioMuter::default();
        let path = Path::new("dictation-mute.json");
        muter.set_muted(true);
        assert_eq!(
            muter.mute_for_dictation(path).unwrap(),
            MuteOutcome::AlreadyMuted
        );
        assert!(!muter.recover_from_crash_marker(path).unwrap());
        assert!(muter.muted());
        muter.set_muted(false);
        assert_eq!(muter.mute_for_dictation(path).unwrap(), MuteOutcome::Muted);
        assert!(muter.muted());
        muter.set_muted(false);
        assert!(matches!(
            muter.mute_for_dictation(path),
            Err(Error::AlreadyExists(_))
        ));
        muter.set_muted(true);
        assert!(muter.recover_from_crash_marker(path).unwrap());
        assert!(!muter.muted());
        assert!(!muter.recover_from_crash_marker(path).unwrap());
        assert_eq!(muter.calls().len(), 6);
    }

    #[test]
    fn fake_dictation_overlay_records_placement_and_presence() {
        use super::*;
        use crate::overlay::{
            DictationOverlayPlacement, OverlayCapability, OverlayRect, RecordingOverlay as _,
        };

        let overlay = FakeRecordingOverlay::new(OverlayCapability::NonactivatingPanel);
        let notch = crate::NotchGeometry {
            screen_frame: OverlayRect::new(0.0, 0.0, 1000.0, 600.0),
            notch_rect: OverlayRect::new(450.0, 580.0, 100.0, 20.0),
            top_inset: 20.0,
        };
        *lock(&overlay.notch) = Some(notch);
        assert_eq!(overlay.notch_geometry_at_pointer(), Some(notch));
        let guard = overlay
            .present_dictation_popup(&NoHandle, DictationOverlayPlacement::Notch)
            .unwrap();
        overlay
            .reposition_dictation_popup(&NoHandle, DictationOverlayPlacement::Bottom)
            .unwrap();
        drop(guard);
        assert_eq!(
            overlay.calls(),
            [
                OverlayCall::PresentDictation(DictationOverlayPlacement::Notch),
                OverlayCall::RepositionDictation(DictationOverlayPlacement::Bottom),
                OverlayCall::Released,
            ]
        );
    }

    #[test]
    fn playback_rate_changes_full_audio_and_leaves_sample_ranges_at_normal_speed() {
        use crate::AudioPlayer as _;
        let mut player = super::FakeAudioPlayer::new(100.);
        let path = std::path::Path::new("synthetic.wav");
        player.set_rate(1.5).unwrap();
        player.play(path, 10., None).unwrap();
        player.advance(4.);
        assert_eq!(player.position_s(), Some(16.));
        player.pause();
        player.set_rate(0.75).unwrap();
        player.advance(4.);
        assert_eq!(player.position_s(), Some(16.));
        player.resume().unwrap();
        player.advance(4.);
        assert_eq!(player.position_s(), Some(19.));
        player.play(path, 20., Some(30.)).unwrap();
        player.set_rate(2.).unwrap();
        player.advance(2.);
        assert_eq!(player.position_s(), Some(22.));
        assert!(player.set_rate(f32::NAN).is_err());
    }

    use super::*;

    #[test]
    fn simple_fakes_behave() {
        let probe = FakeProcessProbe::new(42);
        assert!(probe.is_alive(42));
        probe.set_alive(7, true);
        assert!(probe.is_alive(7));
        probe.set_alive(7, false);
        assert!(!probe.is_alive(7));

        let secrets = FakeSecretStore::default();
        secrets.set("k", "v").unwrap();
        assert_eq!(secrets.get("k").unwrap().as_deref(), Some("v"));
        secrets.delete("k").unwrap();
        assert_eq!(secrets.get("k").unwrap(), None);

        let cap = FakeCapture::new(48_000, vec![0.1; 3]);
        cap.set_excluded_pids(&[7]).unwrap();
        assert_eq!(*lock(&cap.excluded), vec![7]);
        let (tx, rx) = std::sync::mpsc::channel();
        let sink: MicSink = Box::new(move |c: MicChunk| tx.send(c.samples_mono_f32.len()).unwrap());
        let session = SystemAudioCapture::start(&cap, sink).unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), vec![3]);
        session.stop().unwrap();
        assert_eq!(cap.stopped.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn fake_mic_produces_a_sine_with_levels() {
        let mic = FakeMicCapture::new(16_000);
        assert_eq!(mic.devices().unwrap().len(), 1);
        let (tx, rx) = std::sync::mpsc::channel();
        let session = mic
            .start(Some("fake-mic"), Box::new(move |c| tx.send(c).unwrap()))
            .unwrap();
        assert_eq!(session.sample_rate(), 16_000);
        let chunks: Vec<MicChunk> = rx.try_iter().collect();
        assert_eq!(chunks.len(), 10);
        for c in &chunks {
            assert_eq!(c.samples_mono_f32.len(), 1_600);
            assert!((c.level_peak - 0.5).abs() < 0.01, "{}", c.level_peak);
            // A sine's RMS is its amplitude / sqrt(2).
            assert!(
                (c.level_rms - 0.5 / 2f32.sqrt()).abs() < 0.01,
                "{}",
                c.level_rms
            );
        }
        assert!(session.failure().is_none());
        // The sink lives until stop: the channel is still connected.
        assert!(matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        session.stop().unwrap();
        assert!(matches!(
            rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
        assert_eq!(mic.stopped.load(Ordering::SeqCst), 1);
        assert!(mic.start(Some("missing"), Box::new(|_| {})).is_err());
        assert_eq!(*lock(&mic.started), vec![Some("fake-mic".to_owned())]);
    }

    #[test]
    fn fake_mic_failure_drops_the_sink() {
        let mut mic = FakeMicCapture::new(8_000);
        mic.failure = Some("device lost".into());
        let (tx, rx) = std::sync::mpsc::channel();
        let session = mic
            .start(None, Box::new(move |c| tx.send(c).unwrap()))
            .unwrap();
        assert_eq!(rx.iter().count(), 10);
        assert_eq!(session.failure().as_deref(), Some("device lost"));
    }

    #[test]
    fn fake_player_tracks_position_and_end() {
        let mut p = FakeAudioPlayer::new(60.0);
        assert!(p.can_play_natively(Path::new("a.WAV")));
        assert!(!p.can_play_natively(Path::new("a.ogg")));
        assert!(p.play(Path::new("a.ogg"), 0.0, None).is_err());
        assert_eq!(p.poll(), PlayerState::Stopped);

        p.play(Path::new("a.m4a"), 10.0, Some(12.0)).unwrap();
        assert!(p.is_playing());
        p.advance(1.0);
        assert_eq!(p.poll(), PlayerState::Playing { position_s: 11.0 });
        p.pause();
        p.advance(5.0);
        assert_eq!(p.poll(), PlayerState::Paused { position_s: 11.0 });
        p.resume().unwrap();
        p.advance(1.5);
        assert_eq!(p.position_s(), Some(12.0));
        assert_eq!(p.poll(), PlayerState::Finished { position_s: 12.0 });
        assert_eq!(p.poll(), PlayerState::Stopped);
        assert_eq!(p.position_s(), None);
        assert!(p.resume().is_err());

        p.play(Path::new("a.mp3"), 59.0, None).unwrap();
        p.advance(2.0);
        assert_eq!(p.poll(), PlayerState::Finished { position_s: 60.0 });
        assert_eq!(p.played.len(), 2);
    }

    #[test]
    fn fake_player_prepares_off_thread_and_refuses_stale_results() {
        use crate::player::{PLAYBACK_CANCELLED, PLAYBACK_SUPERSEDED};

        let mut p = FakeAudioPlayer::new(10.0);
        p.probe_delay = Duration::from_secs(30);
        let first = p.prepare(Path::new("a.m4a")).unwrap();
        assert!(p.is_preparing());
        let first = std::thread::spawn(move || first.run());
        // A newer request supersedes the first while it is still probing.
        p.probe_delay = Duration::from_millis(20);
        let second = p.prepare(Path::new("b.m4a")).unwrap();
        let first = first.join().unwrap();
        assert_eq!(first.unwrap_err().code(), PLAYBACK_CANCELLED);
        let second = std::thread::spawn(move || second.run())
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(second.duration_s(), Some(10.0));
        p.play_prepared(second, 2.0, Some(4.0)).unwrap();
        assert_eq!(p.played, [(PathBuf::from("b.m4a"), 2.0, Some(4.0))]);
        assert!(!p.is_preparing());

        // Stopping supersedes a finished preparation that was not played yet.
        p.probe_delay = Duration::ZERO;
        let stale = p.prepare(Path::new("c.m4a")).unwrap().run().unwrap();
        p.stop();
        assert_eq!(
            p.play_prepared(stale, 0.0, None).unwrap_err().code(),
            PLAYBACK_SUPERSEDED
        );
        assert_eq!(p.poll(), PlayerState::Stopped);

        // Another player's preparation is refused.
        let mut other = FakeAudioPlayer::new(10.0);
        let foreign = other.prepare(Path::new("d.m4a")).unwrap().run().unwrap();
        p.prepare(Path::new("d.m4a")).unwrap();
        assert_eq!(
            p.play_prepared(foreign, 0.0, None).unwrap_err().code(),
            "invalid_input"
        );
        assert!(p.is_preparing());
    }

    #[test]
    fn fake_player_drop_cancels_and_ranges_are_checked() {
        let mut p = FakeAudioPlayer::new(10.0);
        p.probe_delay = Duration::from_secs(30);
        let pending = p.prepare(Path::new("a.m4a")).unwrap();
        drop(p);
        let started = Instant::now();
        assert_eq!(
            pending.run().unwrap_err().code(),
            crate::player::PLAYBACK_CANCELLED
        );
        assert!(started.elapsed() < Duration::from_secs(5));

        let mut p = FakeAudioPlayer::new(10.0);
        for (start, end) in [(-1.0, None), (3.0, Some(3.0)), (f64::NAN, None)] {
            let prepared = p.prepare(Path::new("a.m4a")).unwrap().run().unwrap();
            assert_eq!(
                p.play_prepared(prepared, start, end).unwrap_err().code(),
                "invalid_input"
            );
        }
        assert!(p.played.is_empty());
    }

    #[test]
    fn fake_player_reports_loading_then_eof() {
        let mut p = FakeAudioPlayer::new(10.0);
        p.loading_s = 0.5;
        p.play(Path::new("a.wav"), 9.0, None).unwrap();
        assert_eq!(p.poll(), PlayerState::Loading { position_s: 9.0 });
        p.advance(0.75);
        assert_eq!(p.poll(), PlayerState::Playing { position_s: 9.25 });
        p.advance(5.0);
        assert_eq!(p.position_s(), Some(10.0));
        assert_eq!(p.poll(), PlayerState::Finished { position_s: 10.0 });
        assert_eq!(p.poll(), PlayerState::Stopped);
    }

    #[test]
    fn fake_player_sends_unplayable_recordings_to_the_cache() {
        let mut p = FakeAudioPlayer::new(10.0);
        p.needs_cache.push(PathBuf::from("two.m4a"));
        let error = p.play(Path::new("two.m4a"), 0.0, None).unwrap_err();
        assert_eq!(error.code(), crate::player::PLAYBACK_NEEDS_CACHE);
        assert_eq!(p.poll(), PlayerState::Stopped);
        p.play(Path::new("cache.wav"), 0.0, None).unwrap();
        assert_eq!(p.played, [(PathBuf::from("cache.wav"), 0.0, None)]);
    }

    #[test]
    fn fake_watcher_triggers_until_stopped() {
        let watcher = FakeLibraryWatcher::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let root = Path::new("/lib");
        let handle = watcher
            .watch(root, Box::new(move |paths| tx.send(paths).unwrap()))
            .unwrap();
        assert_eq!(watcher.active(), 1);
        assert_eq!(watcher.trigger(root, vec![root.join("people")]), 1);
        assert_eq!(rx.try_recv().unwrap(), vec![root.join("people")]);
        assert_eq!(watcher.trigger(Path::new("/other"), vec![]), 0);
        handle.stop();
        assert_eq!(watcher.active(), 0);
        assert_eq!(watcher.trigger(root, vec![root.join("people")]), 0);
    }

    #[test]
    fn fake_display_accessibility_reports_what_was_set_and_counts_reads() {
        use crate::DisplayAccessibility as _;
        let fake = FakeDisplayAccessibility::default();
        assert_eq!(fake.preferences(), crate::DisplayPreferences::default());
        let shared = fake.clone();
        shared.set(crate::DisplayPreferences {
            increase_contrast: true,
            reduce_transparency: true,
            forced_colors: false,
            light_accent: Some(0x007aff),
            dark_accent: Some(0x409cff),
        });
        assert!(fake.increase_contrast() && fake.reduce_transparency());
        assert!(!fake.forced_colors());
        assert_eq!(fake.accent(false), Some(0x007aff));
        assert_eq!(fake.accent(true), Some(0x409cff));
        assert_eq!(fake.reads(), 6);

        // Dropping a subscription inside its own callback must not deadlock.
        std::thread_local! {
            static SUB: std::cell::RefCell<Option<Box<dyn crate::DisplaySubscription>>> =
                const { std::cell::RefCell::new(None) };
        }
        let push = FakeDisplayAccessibility::default().with_push_notifications();
        let fired = Arc::new(AtomicUsize::new(0));
        let fired_cb = Arc::clone(&fired);
        let sub = push
            .subscribe_changes(Box::new(move || {
                fired_cb.fetch_add(1, Ordering::SeqCst);
                SUB.with(|slot| {
                    let _ = slot.borrow_mut().take();
                });
            }))
            .unwrap();
        SUB.with(|slot| *slot.borrow_mut() = Some(sub));
        push.set(crate::DisplayPreferences::default());
        push.set(crate::DisplayPreferences::default());
        assert_eq!(fired.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn fake_system_browser_and_status_item() {
        let info = FakeSystemInfo::default();
        assert_eq!(info.cpu_cores(), 10);
        assert_eq!(info.free_disk_bytes(Path::new("/")).unwrap(), 100 << 30);

        let browser = FakeBrowserLauncher::default();
        browser.open("https://example.org/licence").unwrap();
        assert!(browser.open("file:///etc/hosts").is_err());
        assert_eq!(lock(&browser.opened).len(), 1);

        let follow_up = FakeFollowUpLauncher::default();
        let mail = EmailDraft {
            to: vec!["ada@example.invalid".into()],
            subject: "Notes".into(),
            body: String::new(),
        };
        follow_up.open_mail_draft(&mail).unwrap();
        let bad = EmailDraft {
            subject: "Hi\r\nBcc: x@example.invalid".into(),
            ..mail.clone()
        };
        assert_eq!(
            follow_up.open_mail_draft(&bad).unwrap_err().code(),
            "invalid_input"
        );
        assert_eq!(*lock(&follow_up.mail), std::slice::from_ref(&mail));
        assert!(!follow_up.supports_native_reminders());
        let task = TaskDraft {
            title: "Send notes".into(),
            ..TaskDraft::default()
        };
        assert_eq!(
            follow_up
                .create_reminders(std::slice::from_ref(&task))
                .unwrap_err()
                .code(),
            "unsupported"
        );
        let follow_up = FakeFollowUpLauncher::with_native_reminders();
        assert_eq!(
            follow_up.create_reminders(&[]).unwrap_err().code(),
            "invalid_input"
        );
        assert_eq!(
            follow_up
                .create_reminders(&[TaskDraft {
                    title: "   ".into(),
                    ..TaskDraft::default()
                }])
                .unwrap_err()
                .code(),
            "invalid_input"
        );
        assert_eq!(
            follow_up
                .create_reminders(std::slice::from_ref(&task))
                .unwrap(),
            1
        );
        *lock(&follow_up.failure) = Some("no mail client".into());
        assert!(follow_up.open_mail_draft(&mail).is_err());
        assert!(
            follow_up
                .create_reminders(std::slice::from_ref(&task))
                .is_err()
        );
        assert_eq!(*lock(&follow_up.reminders), [task]);

        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let mut item = FakeStatusItem::new(tx);
        item.set_title("BroScribe · 3 speakers to review").unwrap();
        item.set_badge_count(3).unwrap();
        assert_eq!(item.display_title(), "BroScribe · 3 speakers to review");
        let mut off = MenuItemSpec::new("settings", "Settings…");
        off.enabled = false;
        item.set_menu(vec![
            MenuItemSpec::new("open-app", "Open BroScribe"),
            MenuItemSpec::separator(),
            off,
        ])
        .unwrap();
        assert!(item.click("open-app"));
        assert!(!item.click("settings"));
        assert!(!item.click(""));
        assert_eq!(rx.try_recv().unwrap(), "open-app");
        assert!(rx.try_recv().is_err());

        // Without an enabled default item, activation sends nothing.
        assert!(!item.activate());
        assert!(!item.secondary_activate());
        assert!(rx.try_recv().is_err());

        let mut open = MenuItemSpec::new("open-app", "Open BroScribe");
        open.default = true;
        item.set_menu(vec![
            MenuItemSpec::new("record-start", "Start recording"),
            open,
        ])
        .unwrap();
        assert!(item.activate());
        assert_eq!(rx.try_recv().unwrap(), "open-app");
        assert!(item.secondary_activate());
        assert_eq!(rx.try_recv().unwrap(), "open-app");
        assert!(rx.try_recv().is_err());

        assert_eq!(dialog_button_order_override(), None);
        {
            let outer = FakeDialogButtonOrder::new(crate::DialogButtonOrder::ActionFirst);
            assert_eq!(outer.order(), crate::DialogButtonOrder::ActionFirst);
            assert_eq!(
                dialog_button_order_override(),
                Some(crate::DialogButtonOrder::ActionFirst)
            );
            {
                let inner = FakeDialogButtonOrder::new(crate::DialogButtonOrder::CancelFirst);
                assert_eq!(inner.order(), crate::DialogButtonOrder::CancelFirst);
                assert_eq!(
                    dialog_button_order_override(),
                    Some(crate::DialogButtonOrder::CancelFirst)
                );
            }
            assert_eq!(
                dialog_button_order_override(),
                Some(crate::DialogButtonOrder::ActionFirst)
            );
        }
        assert_eq!(dialog_button_order_override(), None);
    }

    #[test]
    fn fake_application_discovery_and_install_location_are_configurable() {
        let mut system = FakeSystemInfo::default();
        let aliases = ["test.alias".into(), "test.application".into()];
        assert_eq!(system.application_installed(&aliases), None);
        system.installed_applications = Some(HashSet::new());
        assert_eq!(system.application_installed(&aliases), Some(false));
        system.installed_applications = Some(HashSet::from([aliases[1].clone()]));
        assert_eq!(system.application_installed(&aliases), Some(true));

        let autostart = FakeAutostart::default();
        assert!(!autostart.agent_install_location_advisory());
        autostart
            .agent_install_location_advisory
            .store(true, Ordering::SeqCst);
        assert!(autostart.agent_install_location_advisory());
    }

    #[test]
    fn fake_standard_overlay_records_presentations_and_can_fail() {
        use crate::overlay::{OverlayCapability, RecordingOverlay as _};

        let overlay = FakeRecordingOverlay::new(OverlayCapability::Standard);
        assert!(overlay.present_standard(&NoHandle).is_ok());
        overlay.fail_standard.store(true, Ordering::SeqCst);
        assert!(overlay.present_standard(&NoHandle).is_err());
        assert_eq!(overlay.standard_presentations.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn fake_announcer_records_non_empty_announcements_in_order() {
        let announcer = FakeAnnouncer::new();
        announcer.announce("Saving…", AnnouncementPriority::Medium);
        announcer.announce("Disk space is low.", AnnouncementPriority::High);
        announcer.announce("", AnnouncementPriority::Medium);
        assert_eq!(
            announcer.announcements(),
            vec![
                ("Saving…".to_owned(), AnnouncementPriority::Medium),
                ("Disk space is low.".to_owned(), AnnouncementPriority::High),
            ]
        );
        assert_eq!(announcer.take().len(), 2);
        assert!(announcer.announcements().is_empty());
    }

    #[test]
    fn fake_status_icon_place_is_scoped_and_restores_the_previous_one() {
        use crate::StatusIconPlace;
        assert_eq!(status_icon_place_override(), None);
        {
            let _outer = FakeStatusIconPlace::new(StatusIconPlace::SystemTray);
            {
                let _inner = FakeStatusIconPlace::new(StatusIconPlace::NoTrayHost);
                assert_eq!(
                    status_icon_place_override(),
                    Some(StatusIconPlace::NoTrayHost)
                );
            }
            assert_eq!(
                status_icon_place_override(),
                Some(StatusIconPlace::SystemTray)
            );
        }
        assert_eq!(status_icon_place_override(), None);
    }

    /// The "running app" side of a fake channel: answers every request
    /// with `done` on its own thread until the channel closes.
    fn answering_app(
        mut requests: crate::HandoffReceiver,
    ) -> std::thread::JoinHandle<Vec<crate::HandoffRequest>> {
        std::thread::spawn(move || {
            let mut handled = Vec::new();
            while let Some(handoff) = crate::shell::next_handoff_blocking(&mut requests) {
                handled.push(handoff.request);
                handoff.done();
            }
            handled
        })
    }

    #[test]
    fn fake_instance_channel_delivers_to_the_one_listener() {
        use crate::{HandoffRequest, InstanceChannel as _};
        let channel = FakeInstanceChannel::new();
        // Nobody listens yet: the second launch's request fails.
        assert!(matches!(
            channel.send(HandoffRequest::Show, Duration::from_secs(5)),
            Err(Error::NotFound(_))
        ));
        let (sender, requests) = crate::handoff_channel();
        let listener = channel.listen(sender).unwrap();
        assert!(channel.is_listening());
        let (other, _unused) = crate::handoff_channel();
        assert!(matches!(
            channel.clone().listen(other),
            Err(Error::AlreadyExists(_))
        ));
        let app = answering_app(requests);
        channel
            .clone()
            .send(HandoffRequest::Show, Duration::from_secs(5))
            .unwrap();
        channel.fail_sends(true);
        assert!(
            channel
                .send(HandoffRequest::Show, Duration::from_secs(5))
                .is_err()
        );
        channel.fail_sends(false);
        let answered = channel.deliver(HandoffRequest::Show).unwrap();
        answered
            .recv_timeout(Duration::from_secs(5))
            .expect("answered");
        drop(listener);
        assert!(!channel.is_listening());
        assert!(channel.deliver(HandoffRequest::Show).is_err());
        assert_eq!(app.join().unwrap(), [HandoffRequest::Show; 2]);
        assert!(
            channel
                .send(HandoffRequest::Show, Duration::from_secs(5))
                .is_err()
        );
        assert_eq!(channel.sent(), [HandoffRequest::Show; 6]);
    }

    #[test]
    fn fake_activation_records_policies_and_activations_in_order() {
        use crate::{ActivationPolicy, AppActivation as _};
        let fake = FakeActivation::new();
        fake.set_activation_policy(ActivationPolicy::Regular, &mut ());
        fake.activate(&mut ());
        fake.set_activation_policy(ActivationPolicy::Accessory, &mut ());
        assert_eq!(
            fake.calls(),
            [
                ActivationCall::Policy(ActivationPolicy::Regular),
                ActivationCall::Activate,
                ActivationCall::Policy(ActivationPolicy::Accessory),
            ]
        );
        assert_eq!(
            fake.policies(),
            [ActivationPolicy::Regular, ActivationPolicy::Accessory]
        );
        fake.clear();
        assert!(fake.calls().is_empty());
    }
}

/// Records assistive-technology announcements for tests.
#[derive(Clone, Debug, Default)]
pub struct FakeAnnouncer {
    announcements: Arc<Mutex<Vec<(String, AnnouncementPriority)>>>,
}

impl FakeAnnouncer {
    pub fn new() -> Self {
        Self::default()
    }

    /// All recorded `(text, priority)` pairs in arrival order.
    pub fn announcements(&self) -> Vec<(String, AnnouncementPriority)> {
        lock(&self.announcements).clone()
    }

    /// Drains and returns all recorded `(text, priority)` pairs.
    pub fn take(&self) -> Vec<(String, AnnouncementPriority)> {
        std::mem::take(&mut *lock(&self.announcements))
    }

    /// Clears recorded announcements.
    pub fn clear(&self) {
        lock(&self.announcements).clear();
    }
}

impl Announcer for FakeAnnouncer {
    fn announce(&self, text: &str, priority: AnnouncementPriority) {
        if !text.is_empty() {
            lock(&self.announcements).push((text.to_owned(), priority));
        }
    }
}

/// One scripted native file prompt result.
pub struct FakeImportPathPicker(pub Option<Vec<std::path::PathBuf>>);

impl crate::ui::ImportPathPicker for FakeImportPathPicker {
    fn pick(
        &self,
        _: crate::ui::ImportPathRequest,
    ) -> futures::future::LocalBoxFuture<
        'static,
        std::result::Result<Option<Vec<std::path::PathBuf>>, String>,
    > {
        Box::pin(futures::future::ready(Ok(self.0.clone())))
    }
}

pub struct FakeImportFileDrop(pub Vec<std::path::PathBuf>);

impl crate::ui::ImportFileDrop for FakeImportFileDrop {
    fn paths(&self) -> &[std::path::PathBuf] {
        &self.0
    }
}

/// File chooser and file manager on a test UI loop. Records both interactions.
#[derive(Default)]
pub struct FakeFileActions {
    pub selected: Option<PathBuf>,
    pub prompts: std::cell::RefCell<Vec<(PathBuf, String)>>,
    pub revealed: std::cell::RefCell<Vec<PathBuf>>,
}

impl<Ui> crate::paths::FileActions<Ui> for FakeFileActions {
    fn choose_save_path(
        &self,
        _: &Ui,
        directory: &std::path::Path,
        name: &str,
    ) -> crate::paths::SavePath {
        self.prompts
            .borrow_mut()
            .push((directory.to_owned(), name.to_owned()));
        Box::pin(std::future::ready(Ok(self.selected.clone())))
    }

    fn reveal(&self, _: &Ui, path: &std::path::Path) {
        self.revealed.borrow_mut().push(path.to_owned());
    }
}
