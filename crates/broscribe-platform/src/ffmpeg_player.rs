//! Fallback [`AudioPlayer`] through an `ffplay` subprocess, for platforms
//! without a native player in use (Windows, Linux).
//!
//! `ffplay -nodisp -autoexit` plays from a start offset for a duration.
//! Multi-track recordings (one `mic` and one `system` track) are mixed with a
//! lavfi `amovie … amix` graph, since ffplay plays one audio stream otherwise.
//! The position is the wall clock since the process started; pausing ends
//! the process and resuming starts a new one at the paused position (Windows
//! has no portable way to suspend a child), so a resume can repeat a few
//! milliseconds. ffplay ends a bounded clip itself: that clock also counts
//! the time ffplay takes to start, so it never cuts a clip short.
//!
//! Track and protocol probing run in [`PlaybackPreparation::run`], off the
//! UI loop. Stopped `ffplay` children are killed at once and reaped by one
//! background thread that waits at most [`REAP_TIMEOUT`] for each.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, LazyLock, OnceLock, mpsc};
use std::time::{Duration, Instant};

use broscribe_core::cleanup::OpenPlaybackCache;
use serde::Deserialize;

use crate::bounded::output_within;
use crate::ffmpeg_decoder::{file_url, find_binary};
use crate::media::{MAX_DECODE_OUTPUT_S, MAX_PLAUSIBLE_DURATION_S};
use crate::player::{
    PREPARE_TIMEOUT, PlaybackPreparation, PlaybackRequests, PreparedPlayback, ProbedPlayback,
    check_audio_file, check_range, playback_cache_changed,
};
use crate::{AudioPlayer, Error, PlayerState, Result};

#[derive(Debug)]
pub struct FfplayPlayer {
    ffplay: Option<PathBuf>,
    ffprobe: Option<PathBuf>,
    /// Windows caches use fd: on inherited stdin. Remember the probe for
    /// this player, including a reason when the protocol is unavailable.
    cache_fd: Option<Arc<OnceLock<Option<&'static str>>>>,
    current: Option<Current>,
    requests: PlaybackRequests,
    rate: f32,
    /// Why a stopped or paused `ffplay` may still be playing: reported by
    /// the next [`AudioPlayer::poll`].
    stop_failure: Option<String>,
}

#[derive(Debug)]
struct Current {
    path: PathBuf,
    cache: Option<OpenPlaybackCache>,
    tracks: Vec<usize>,
    end_s: Option<f64>,
    duration_s: Option<f64>,
    start_time_s: Option<f64>,
    rate: f32,
    state: Playback,
}

#[derive(Debug)]
enum Playback {
    Running {
        child: Child,
        from_s: f64,
        started: Instant,
    },
    Paused {
        at_s: f64,
    },
}

/// How long past a clip's end by the wall clock ffplay may still run (its
/// start-up, a slow output device) before it counts as stuck.
const CLIP_END_GRACE: Duration = Duration::from_secs(5);

impl FfplayPlayer {
    /// Finds `ffplay` and `ffprobe` in `PATH`, then in the usual extra folders.
    pub fn locate() -> Self {
        Self::with_binaries(find_binary("ffplay"), find_binary("ffprobe"))
    }

    pub fn with_binaries(ffplay: Option<PathBuf>, ffprobe: Option<PathBuf>) -> Self {
        Self {
            ffplay,
            ffprobe,
            cache_fd: cfg!(windows).then(Arc::default),
            current: None,
            requests: PlaybackRequests::new(),
            rate: 1.0,
            stop_failure: None,
        }
    }

    pub fn is_available(&self) -> bool {
        self.ffplay.is_some() && self.ffprobe.is_some()
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn(
        &self,
        path: &Path,
        tracks: &[usize],
        cache_file: Option<File>,
        from_s: f64,
        end_s: Option<f64>,
        duration_s: Option<f64>,
        start_time_s: Option<f64>,
        rate: f32,
    ) -> Result<Child> {
        let ffplay = self.ffplay.as_deref().ok_or_else(|| {
            Error::Unsupported("ffplay is not installed; cannot play audio".into())
        })?;
        if cache_file.is_some()
            && let Some(cache_fd) = &self.cache_fd
            && let Some(reason) = cache_fd.get().copied().unwrap_or(Some(FD_PROBE_FAILED))
        {
            return Err(Error::Service {
                code: "playback_cache_fd_unavailable",
                message: reason.into(),
            });
        }
        let args = ffplay_args(
            path,
            tracks,
            from_s,
            end_s,
            duration_s,
            start_time_s,
            rate,
            cache_file.is_some(),
        );
        let mut command = Command::new(ffplay);
        crate::bounded::hide_console_window(&mut command);
        command
            .args(args)
            .stdin(cache_file.map_or_else(Stdio::null, Stdio::from))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Error::io(format!("running {}", ffplay.display()), e))
    }

    /// Ends the running child, if any, without waiting for it.
    fn end_current(&mut self) {
        if let Some(current) = self.current.take()
            && let Playback::Running { child, .. } = current.state
        {
            self.end_child(child);
        }
    }

    fn end_child(&mut self, child: Child) {
        if let Some(failure) = kill_and_reap(child) {
            self.stop_failure = Some(failure);
        }
    }
}

/// Track lists are a few short lines; anything larger is not ffprobe's answer.
const PROBE_MAX_OUTPUT: usize = 64 * 1024;
const FD_PROBE_FAILED: &str = "BroScribe couldn’t check ffplay’s fd protocol. Check your FFmpeg installation and restart BroScribe.";

fn probe_cache_fd(ffplay: &Path) -> Option<&'static str> {
    let result = output_within(
        Command::new(ffplay).args(["-hide_banner", "-protocols"]),
        Duration::from_secs(2),
        PROBE_MAX_OUTPUT,
        None,
    );
    let Ok(output) = result else {
        return Some(FD_PROBE_FAILED);
    };
    if !output.status.success() {
        return Some(FD_PROBE_FAILED);
    }
    let protocols = String::from_utf8_lossy(&output.stdout);
    let has_fd = protocols
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != "Input:")
        .take_while(|line| *line != "Output:")
        .any(|line| line == "fd");
    (!has_fd).then_some(
        "This version of ffplay doesn’t support the fd protocol needed for playback copies. Install a newer FFmpeg build and restart BroScribe.",
    )
}

/// Checks `path` and lists its audio streams and length (background thread).
fn probe_tracks(ffprobe: &Path, path: &Path, cancel: &AtomicBool) -> Result<ProbedPlayback> {
    check_audio_file(path)?;
    let mut command = Command::new(ffprobe);
    command
        .args([
            "-v",
            "error",
            "-select_streams",
            "a",
            "-show_entries",
            "stream=index,start_time:format=duration,start_time",
            "-of",
            "json",
        ])
        .arg(file_url(path));
    let output = output_within(
        &mut command,
        PREPARE_TIMEOUT,
        PROBE_MAX_OUTPUT,
        Some(cancel),
    )?;
    if !output.status.success() {
        return Err(Error::Decode(format!(
            "ffprobe failed with {}",
            output.status
        )));
    }
    parse_probe(&output.stdout)
}

#[derive(Deserialize)]
struct ProbeOutput {
    #[serde(default)]
    streams: Vec<ProbeStream>,
    format: Option<ProbeFormat>,
}

#[derive(Deserialize)]
struct ProbeStream {
    index: usize,
    start_time: Option<String>,
}

#[derive(Deserialize)]
struct ProbeFormat {
    duration: Option<String>,
    start_time: Option<String>,
}

fn parse_finite_seconds(raw: Option<&str>) -> Option<f64> {
    raw.and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

/// Every audio stream is required (never silently omitted); the length and
/// container start time are optional metadata.
fn parse_probe(stdout: &[u8]) -> Result<ProbedPlayback> {
    let output: ProbeOutput = serde_json::from_slice(stdout)
        .map_err(|e| Error::Decode(format!("ffprobe returned an invalid answer: {e}")))?;
    if output.streams.is_empty() {
        return Err(Error::Decode("no audio tracks to play".into()));
    }
    let format_start = output
        .format
        .as_ref()
        .and_then(|f| parse_finite_seconds(f.start_time.as_deref()));
    let stream_start = output
        .streams
        .iter()
        .filter_map(|s| parse_finite_seconds(s.start_time.as_deref()))
        .reduce(f64::min);
    Ok(ProbedPlayback {
        tracks: output.streams.iter().map(|s| s.index).collect(),
        duration_s: output
            .format
            .and_then(|f| parse_finite_seconds(f.duration.as_deref())),
        start_time_s: format_start.or(stream_start),
    })
}

/// Finite upper bound (24 hours) for open-ended multi-track playback,
/// preventing corrupt trailing timestamp jumps or multi-day declared durations
/// from expanding unboundedly inside `aresample`.
const MAX_OPEN_MIX_PLAYBACK_S: f64 = MAX_DECODE_OUTPUT_S;

/// Arguments for playing the absolute audio stream indices `tracks` of `path` from `from_s`,
/// stopping at `end_s`.
#[allow(clippy::too_many_arguments)]
fn ffplay_args(
    path: &Path,
    tracks: &[usize],
    from_s: f64,
    end_s: Option<f64>,
    duration_s: Option<f64>,
    start_time_s: Option<f64>,
    rate: f32,
    verified_cache: bool,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> =
        ["-nodisp", "-autoexit", "-hide_banner", "-loglevel", "error"]
            .into_iter()
            .map(Into::into)
            .collect();
    let from_s = from_s.max(0.0);
    let duration = end_s.map(|end| (end - from_s).max(0.0));
    if verified_cache || tracks.len() <= 1 {
        args.push("-ss".into());
        args.push(format!("{from_s:.3}").into());
        if let Some(d) = duration {
            args.push("-t".into());
            args.push(format!("{d:.3}").into());
        }
        if rate != 1.0 {
            args.extend(["-af".into(), format!("atempo={rate}").into()]);
        }
        if verified_cache {
            // Generated caches are mixed WAVs. Inherited stdin stays seekable.
            let input = if cfg!(windows) {
                "fd:"
            } else {
                "file:/dev/fd/0"
            };
            args.extend(["-f".into(), "wav".into(), input.into()]);
        } else {
            args.push(file_url(path));
        }
    } else {
        let file = escape_filter_value(&path.to_string_lossy());
        // `amovie`'s `sp` seeks relative to container `start_time` (coarse to the
        // preceding cluster/keyframe), while decoded frames retain container PTS.
        // Always cap each branch with a finite `atrim:end` before `aresample`
        // (clip end, plausible `duration_s + 1 s`, or `MAX_OPEN_MIX_PLAYBACK_S`
        // when both are absent/implausible) so corrupt trailing timestamp jumps
        // cannot expand unboundedly, rebase every branch to the shared seek
        // origin, and fill gaps > 100 ms / late starts with silence so `amix`
        // keeps alignment without hard-trimming small container jitter.
        let base_s = start_time_s.filter(|t| t.is_finite()).unwrap_or(0.0);
        let origin_s = base_s + from_s;
        let max_open_end_s = origin_s + MAX_OPEN_MIX_PLAYBACK_S;
        let origin_end_s = duration
            .map(|d| origin_s + d)
            .or_else(|| {
                duration_s
                    .filter(|d| d.is_finite() && *d >= 0.0 && *d <= MAX_PLAUSIBLE_DURATION_S)
                    .map(|d| (base_s + d + 1.0).clamp(origin_s, max_open_end_s))
            })
            .unwrap_or(max_open_end_s);
        let mut graph = String::new();
        for (i, stream_index) in tracks.iter().enumerate() {
            graph.push_str(&format!(
                "amovie={file}:si={stream_index}:sp={from_s:.3},atrim=start={origin_s:.3}:end={origin_end_s:.3},asetpts=PTS-({origin_s:.3})/TB,aresample=async=1:min_hard_comp=0.1:first_pts=0[a{i}];"
            ));
        }
        for i in 0..tracks.len() {
            graph.push_str(&format!("[a{i}]"));
        }
        // `normalize=0`: each track keeps its own level, as a native mixer plays them.
        graph.push_str(&format!("amix=inputs={}:normalize=0", tracks.len()));
        if let Some(d) = duration {
            // ffplay exits without playing out its last buffer: let that be silence.
            graph.push_str(&format!(",atrim=duration={d:.3},apad=pad_dur=0.25"));
        }
        if rate != 1.0 {
            graph.push_str(&format!(",atempo={rate}"));
        }
        graph.push_str("[out0]");
        args.extend(["-f".into(), "lavfi".into(), "-i".into(), graph.into()]);
    }
    args
}

/// Escapes a filter option value for a filtergraph description: first the
/// option level (`\`, `'`, `:`), then the graph level (`\`, `'`, `[`, `]`,
/// `,`, `;`).
fn escape_filter_value(value: &str) -> String {
    let escape = |s: &str, special: &[char]| {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            if special.contains(&c) {
                out.push('\\');
            }
            out.push(c);
        }
        out
    };
    let option = escape(value, &['\\', '\'', ':']);
    escape(&option, &['\\', '\'', '[', ']', ',', ';'])
}

/// Longest wait for a killed `ffplay` to exit before the reaper gives up on it.
pub const REAP_TIMEOUT: Duration = Duration::from_secs(5);
const REAP_POLL: Duration = Duration::from_millis(50);

/// Kills `child` without waiting and hands it to the reaper. Returns why it
/// may still be running when the kill failed.
fn kill_and_reap(mut child: Child) -> Option<String> {
    let pid = child.id();
    let failure = match child.kill() {
        Ok(()) => None,
        Err(e) => match child.try_wait() {
            Ok(Some(_)) => return None,
            _ => Some(format!("could not stop ffplay (process {pid}): {e}")),
        },
    };
    if !matches!(child.try_wait(), Ok(Some(_))) {
        reap_in_background(child);
    }
    failure
}

/// One reaper thread for every stopped child: never blocks the caller, and
/// waits at most [`REAP_TIMEOUT`] per child.
fn reap_in_background(child: Child) {
    static REAPER: LazyLock<Option<mpsc::Sender<Child>>> = LazyLock::new(|| {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("ffplay-reaper".into())
            .spawn(move || reap_loop(rx))
            .ok()
            .map(|_| tx)
    });
    let unsent = match &*REAPER {
        Some(tx) => tx.send(child).err().map(|e| e.0),
        None => Some(child),
    };
    if let Some(child) = unsent {
        tracing::warn!(
            pid = child.id(),
            "no reaper thread for a stopped ffplay; it exits unreaped"
        );
    }
}

fn reap_loop(rx: mpsc::Receiver<Child>) {
    let mut children: Vec<(Child, Instant)> = Vec::new();
    loop {
        let received = if children.is_empty() {
            match rx.recv() {
                Ok(child) => Some(child),
                Err(_) => return,
            }
        } else {
            match rx.recv_timeout(REAP_POLL) {
                Ok(child) => Some(child),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    std::thread::sleep(REAP_POLL);
                    None
                }
            }
        };
        let deadline = Instant::now() + REAP_TIMEOUT;
        children.extend(
            received
                .into_iter()
                .chain(rx.try_iter())
                .map(|child| (child, deadline)),
        );
        reap_ready(&mut children, Instant::now());
    }
}

/// Drops children that exited, and those past their deadline (killed once
/// more and logged).
fn reap_ready(children: &mut Vec<(Child, Instant)>, now: Instant) {
    children.retain_mut(|(child, deadline)| match child.try_wait() {
        Ok(Some(_)) => false,
        Ok(None) if now < *deadline => true,
        Ok(None) => {
            let _ = child.kill();
            tracing::warn!(
                pid = child.id(),
                "ffplay did not exit within {} s of being killed; no longer waiting",
                REAP_TIMEOUT.as_secs()
            );
            false
        }
        Err(e) => {
            tracing::warn!(pid = child.id(), "waiting for a stopped ffplay: {e}");
            false
        }
    });
}

impl Current {
    fn restart_file(&self) -> Result<Option<File>> {
        self.cache
            .as_ref()
            .map(|cache| cache.reopen_if_current().ok_or_else(playback_cache_changed))
            .transpose()
    }

    fn position_s(&self) -> f64 {
        let pos = match &self.state {
            Playback::Running {
                from_s, started, ..
            } => from_s + started.elapsed().as_secs_f64() * f64::from(self.rate),
            Playback::Paused { at_s } => *at_s,
        };
        // The wall clock runs on while ffplay exits at the end of the file.
        let limit = match (self.end_s, self.duration_s) {
            (Some(end), Some(length)) => Some(end.min(length)),
            (end, length) => end.or(length),
        };
        limit.map_or(pos, |limit| pos.min(limit))
    }
}

impl AudioPlayer for FfplayPlayer {
    /// ffplay decodes whatever ffmpeg does; the file is checked when prepared.
    fn can_play_natively(&self, _path: &Path) -> bool {
        self.is_available()
    }

    fn prepare(&mut self, path: &Path) -> Result<PlaybackPreparation> {
        let ffplay = self.ffplay.clone().ok_or_else(|| {
            Error::Unsupported("ffplay is not installed; cannot play audio".into())
        })?;
        let ffprobe = self.ffprobe.clone().ok_or_else(|| {
            Error::Unsupported("ffprobe is not installed; cannot inspect audio tracks".into())
        })?;
        let cache_fd = self.cache_fd.clone();
        Ok(self.requests.begin(
            path,
            PREPARE_TIMEOUT,
            Box::new(move |path: &Path, cancel: &AtomicBool| {
                let tracks = probe_tracks(&ffprobe, path, cancel)?;
                if let Some(cache_fd) = &cache_fd {
                    cache_fd.get_or_init(|| probe_cache_fd(&ffplay));
                }
                Ok(tracks)
            }),
        ))
    }

    /// No blocking work beyond spawning ffplay.
    fn play_prepared(
        &mut self,
        mut prepared: PreparedPlayback,
        start_s: f64,
        end_s: Option<f64>,
    ) -> Result<()> {
        check_range(start_s, end_s)?;
        self.requests.accept(&prepared)?;
        let tracks = prepared.tracks().to_vec();
        let rate = if end_s.is_some() { 1.0 } else { self.rate };
        let cache = prepared.take_cache();
        let cache_file = cache
            .as_ref()
            .map(|cache| cache.clone_if_current().ok_or_else(playback_cache_changed))
            .transpose()?;
        let duration_s = prepared.duration_s();
        let start_time_s = prepared.start_time_s();
        let child = self.spawn(
            prepared.path(),
            &tracks,
            cache_file,
            start_s,
            end_s,
            duration_s,
            start_time_s,
            rate,
        )?;
        self.end_current();
        self.current = Some(Current {
            path: prepared.path().to_path_buf(),
            cache,
            tracks,
            end_s,
            duration_s,
            start_time_s,
            rate,
            state: Playback::Running {
                child,
                from_s: start_s,
                started: Instant::now(),
            },
        });
        Ok(())
    }

    fn set_rate_for_start(&mut self, rate: f32) -> Result<()> {
        crate::player::check_rate(rate)?;
        self.rate = rate;
        Ok(())
    }

    fn set_rate(&mut self, rate: f32) -> Result<()> {
        crate::player::check_rate(rate)?;
        if let Some(current) = &self.current
            && current.end_s.is_none()
            && current.rate != rate
        {
            if matches!(current.state, Playback::Running { .. }) {
                let from_s = current.position_s();
                let child = self.spawn(
                    &current.path,
                    &current.tracks,
                    current.restart_file()?,
                    from_s,
                    None,
                    current.duration_s,
                    current.start_time_s,
                    rate,
                )?;
                let current = self.current.as_mut().expect("current playback");
                let old = std::mem::replace(
                    &mut current.state,
                    Playback::Running {
                        child,
                        from_s,
                        started: Instant::now(),
                    },
                );
                current.rate = rate;
                if let Playback::Running { child, .. } = old {
                    self.end_child(child);
                }
            } else if let Some(current) = &mut self.current {
                current.rate = rate;
            }
        }
        self.rate = rate;
        Ok(())
    }

    fn pause(&mut self) {
        let Some(current) = &mut self.current else {
            return;
        };
        if !matches!(current.state, Playback::Running { .. }) {
            return;
        }
        let at_s = current.position_s();
        if let Playback::Running { child, .. } =
            std::mem::replace(&mut current.state, Playback::Paused { at_s })
        {
            self.end_child(child);
        }
    }

    fn resume(&mut self) -> Result<()> {
        let Some(current) = &self.current else {
            return Ok(());
        };
        let Playback::Paused { at_s } = current.state else {
            return Ok(());
        };
        let child = self.spawn(
            &current.path,
            &current.tracks,
            current.restart_file()?,
            at_s,
            current.end_s,
            current.duration_s,
            current.start_time_s,
            current.rate,
        )?;
        if let Some(current) = &mut self.current {
            current.state = Playback::Running {
                child,
                from_s: at_s,
                started: Instant::now(),
            };
        }
        Ok(())
    }

    /// Never waits: the ffplay child is killed now and reaped in the
    /// background.
    fn stop(&mut self) {
        self.requests.supersede();
        self.end_current();
    }

    fn position_s(&self) -> Option<f64> {
        self.current.as_ref().map(Current::position_s)
    }

    fn ends_clips(&self) -> bool {
        true
    }

    fn is_playing(&self) -> bool {
        matches!(
            self.current.as_ref().map(|c| &c.state),
            Some(Playback::Running { .. })
        )
    }

    fn poll(&mut self) -> PlayerState {
        if let Some(message) = self.stop_failure.take() {
            self.end_current();
            return PlayerState::Failed { message };
        }
        let Some(current) = &mut self.current else {
            return PlayerState::Stopped;
        };
        let position_s = current.position_s();
        let end_s = current.end_s;
        let (exited, stuck) = match &mut current.state {
            Playback::Paused { .. } => return PlayerState::Paused { position_s },
            Playback::Running {
                child,
                from_s,
                started,
            } => (
                child.try_wait(),
                end_s.is_some_and(|end| {
                    started.elapsed().as_secs_f64() >= end - *from_s + CLIP_END_GRACE.as_secs_f64()
                }),
            ),
        };
        match exited {
            Ok(None) if stuck => {
                self.end_current();
                PlayerState::Failed {
                    message: format!(
                        "ffplay still ran {} s after the end of the clip",
                        CLIP_END_GRACE.as_secs()
                    ),
                }
            }
            Ok(None) => PlayerState::Playing { position_s },
            Ok(Some(status)) if status.success() => {
                self.current = None;
                PlayerState::Finished { position_s }
            }
            Ok(Some(status)) => {
                self.current = None;
                PlayerState::Failed {
                    message: format!("ffplay exited with {status}"),
                }
            }
            Err(e) => {
                self.end_current();
                PlayerState::Failed {
                    message: format!("waiting for ffplay: {e}"),
                }
            }
        }
    }
}

impl Drop for FfplayPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::PLAYBACK_SUPERSEDED;

    fn strings(args: Vec<std::ffi::OsString>) -> Vec<String> {
        args.into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    const FFPLAY_HELPER_ENV: &str = "BROSCRIBE_TEST_FFPLAY_HELPER";

    /// A child that runs until killed or until its piped stdin closes: this
    /// test binary waiting on a test that blocks on stdin.
    fn sleeper() -> Child {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "ffmpeg_player::tests::ffplay_sleeper_helper",
            ])
            .env(FFPLAY_HELPER_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    #[ignore = "helper process for reaping tests"]
    fn ffplay_sleeper_helper() {
        use std::io::Read as _;

        if std::env::var_os(FFPLAY_HELPER_ENV).is_none() {
            return;
        }
        let mut buf = [0u8; 16];
        loop {
            match std::io::stdin().read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn r51_ffplay_inherits_verified_audio_and_refuses_a_replaced_cache_on_resume() {
        use broscribe_core::ledger::{Kind, Owner, Store};
        use broscribe_core::{Library, MeetingId, ops};
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let sha = "ab".repeat(32);
        let id = MeetingId::parse("m-000001").unwrap();
        let path = ops::playback_cache_path(dir.path(), &sha);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "original audio").unwrap();
        Store::cache(dir.path(), lib.root())
            .record(&Owner::Meeting(id.clone()), &path, Kind::PlaybackCache)
            .unwrap();
        let cache = ops::open_ready_playback_cache(&lib, dir.path(), &id, &sha, &path)
            .unwrap()
            .unwrap();

        let fake = dir.path().join("ffplay");
        let heard = dir.path().join("heard");
        let path_arg = path.display();
        let heard_arg = heard.display();
        let script = format!(
            "#!/bin/sh\nprintf replacement > '{path_arg}.new' && mv '{path_arg}.new' '{path_arg}'\ncat > '{heard_arg}'"
        );
        crate::fakes::write_script(&fake, script);

        let mut player = FfplayPlayer::with_binaries(Some(fake), None);
        let probe = Box::new(|_: &Path, _: &AtomicBool| {
            Ok(ProbedPlayback {
                tracks: vec![0],
                duration_s: Some(2.0),
                ..Default::default()
            })
        });
        let prepare = player.requests.begin(&path, PREPARE_TIMEOUT, probe);
        let prepared = prepare.run().unwrap().with_open_cache(cache);
        player.play_prepared(prepared, 0.5, None).unwrap();
        if let Playback::Running { child, .. } = &mut player.current.as_mut().unwrap().state {
            assert!(child.wait().unwrap().success());
        }
        let bytes = fs::read_to_string(heard).unwrap();
        player.pause();
        let resumed = player.resume();
        assert_eq!(bytes, "original audio");
        assert_eq!(
            resumed.unwrap_err().code(),
            crate::player::PLAYBACK_CACHE_CHANGED
        );
        assert!(!player.is_playing());
    }

    #[test]
    fn single_track_seeks_and_limits() {
        let args = strings(ffplay_args(
            Path::new("/m/a.m4a"),
            &[0],
            2.5,
            Some(4.0),
            None,
            None,
            1.0,
            false,
        ));
        assert_eq!(
            args[5..],
            ["-ss", "2.500", "-t", "1.500", "file:/m/a.m4a"].map(String::from)
        );
    }

    #[test]
    fn multi_track_mixes_with_escaped_path() {
        let args = strings(ffplay_args(
            Path::new("C:\\x,y [1]\\a'b.m4a"),
            &[1, 2],
            1.0,
            None,
            None,
            None,
            1.0,
            false,
        ));
        let graph = args.last().unwrap();
        assert!(args.contains(&"lavfi".to_string()));
        assert!(graph.contains(
            ":si=1:sp=1.000,atrim=start=1.000:end=86401.000,asetpts=PTS-(1.000)/TB,aresample=async=1:min_hard_comp=0.1:first_pts=0[a0];"
        ));
        assert!(graph.contains(
            ":si=2:sp=1.000,atrim=start=1.000:end=86401.000,asetpts=PTS-(1.000)/TB,aresample=async=1:min_hard_comp=0.1:first_pts=0[a1];"
        ));
        assert!(graph.ends_with("[a0][a1]amix=inputs=2:normalize=0[out0]"));
        // Implausible container duration also falls back to the finite open-ended bound.
        let implausible = strings(ffplay_args(
            Path::new("/a.m4a"),
            &[1, 2],
            1.0,
            None,
            Some(1e40),
            None,
            1.0,
            false,
        ))
        .pop()
        .unwrap();
        assert!(implausible.contains(":si=1:sp=1.000,atrim=start=1.000:end=86401.000,"));
        // Multi-day plausible duration (7 days) is also clamped to 24 hours from
        // the seek origin so `aresample` stays bounded.
        let seven_day = strings(ffplay_args(
            Path::new("/a.m4a"),
            &[1, 2],
            1.0,
            None,
            Some(MAX_PLAUSIBLE_DURATION_S),
            Some(5.0),
            1.0,
            false,
        ))
        .pop()
        .unwrap();
        assert!(seven_day.contains(":si=1:sp=1.000,atrim=start=6.000:end=86406.000,"));
        // Unbounded playback with known container duration caps `atrim:end` before
        // `aresample` so trailing corrupt jumps cannot expand unboundedly.
        let unbounded_known = strings(ffplay_args(
            Path::new("/a.m4a"),
            &[1, 2],
            1.0,
            None,
            Some(10.0),
            Some(5.0),
            1.0,
            false,
        ))
        .pop()
        .unwrap();
        assert!(unbounded_known.contains(
            ":si=1:sp=1.000,atrim=start=6.000:end=16.000,asetpts=PTS-(6.000)/TB,aresample=async=1:min_hard_comp=0.1:first_pts=0[a0];"
        ));
        let args = ffplay_args(
            Path::new("/a.m4a"),
            &[1, 2],
            1.0,
            Some(1.3),
            Some(10.0),
            Some(5.0),
            1.0,
            false,
        );
        let graph = strings(args).pop().unwrap();
        assert!(
            graph.contains(":si=1:sp=1.000,atrim=start=6.000:end=6.300,asetpts=PTS-(6.000)/TB")
        );
        assert!(graph.ends_with("normalize=0,atrim=duration=0.300,apad=pad_dur=0.25[out0]"));
        // `\` → `\\` (option) → `\\\\` (graph); `'` → `\'` → `\\\'`; `:` → `\:` → `\\:`.
        assert_eq!(
            escape_filter_value("C:\\x,[a]'"),
            "C\\\\:\\\\\\\\x\\,\\[a\\]\\\\\\'"
        );
    }

    /// Runs the actual lavfi graph produced by `ffplay_args` through `ffmpeg`
    /// to inspect the rendered PCM samples.
    #[test]
    fn mixed_mkv_nonzero_seek_offset_rate_and_internal_gaps_align_samples() {
        let Some(ffmpeg) = find_binary("ffmpeg") else {
            eprintln!("skipping: ffmpeg not found");
            return;
        };
        let Some(ffprobe) = find_binary("ffprobe") else {
            eprintln!("skipping: ffprobe not found");
            return;
        };
        let render_graph = |path: &Path,
                            tracks: &[usize],
                            from_s: f64,
                            end_s: Option<f64>,
                            duration_s: Option<f64>,
                            start_time_s: Option<f64>,
                            rate: f32|
         -> Vec<f32> {
            let args = strings(ffplay_args(
                path,
                tracks,
                from_s,
                end_s,
                duration_s,
                start_time_s,
                rate,
                false,
            ));
            let graph = args.last().expect("lavfi graph");
            let out = Command::new(&ffmpeg)
                .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", graph])
                .args(["-ar", "48000", "-ac", "1", "-f", "f32le", "-"])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "ffmpeg graph failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out.stdout
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect()
        };
        let first_tone_s = |samples: &[f32]| -> Option<f64> {
            samples
                .iter()
                .position(|s| s.abs() > 0.05)
                .map(|i| i as f64 / 48_000.0)
        };

        let dir = tempfile::tempdir().unwrap();

        // 1. Two-track 15 s FLAC MKV with non-zero container start_time (5.0 s)
        //    and a 440 Hz tone on track 1 at 12.5..13.5 s (recording-relative).
        let mkv = dir.path().join("two-offset.mkv");
        let made = Command::new(&ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args(["-f", "lavfi", "-i", "anullsrc=r=48000:cl=mono:d=15"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "aevalsrc='if(between(t,12.5,13.5),0.5*sin(2*PI*440*t),0)':s=48000:c=mono:d=15",
            ])
            .args([
                "-map",
                "0:a",
                "-map",
                "1:a",
                "-output_ts_offset",
                "5.0",
                "-c:a",
                "flac",
            ])
            .arg(&mkv)
            .status()
            .unwrap();
        assert!(made.success());

        let cancel = AtomicBool::new(false);
        let probed = probe_tracks(&ffprobe, &mkv, &cancel).unwrap();
        assert_eq!(probed.tracks, [0, 1]);
        assert!(
            probed
                .start_time_s
                .is_some_and(|st| (st - 5.0).abs() < 0.01),
            "expected container start_time ~5.0, got {:?}",
            probed.start_time_s
        );

        // Bounded clip 12.4..14.4 s: tone at 12.5 s must appear at ~0.10 s, never omitted.
        let clip = render_graph(
            &mkv,
            &probed.tracks,
            12.4,
            Some(14.4),
            probed.duration_s,
            probed.start_time_s,
            1.0,
        );
        let onset = first_tone_s(&clip).expect("speaker tone must be present in bounded MKV clip");
        assert!(
            (onset - 0.10).abs() < 0.03,
            "expected tone near 0.10 s after seek, got {onset:.4} s"
        );

        // Resume at 12.4 s and rate change to 1.5x (unbounded) must also align cleanly.
        let fast = render_graph(
            &mkv,
            &probed.tracks,
            12.4,
            None,
            probed.duration_s,
            probed.start_time_s,
            1.5,
        );
        let fast_onset = first_tone_s(&fast).expect("tone must be present after rate change");
        assert!(
            (fast_onset - (0.10 / 1.5)).abs() < 0.03,
            "expected tone near 0.067 s at 1.5x, got {fast_onset:.4} s"
        );

        // 2. Two-track MKV where track 1 has a 1.0..2.0 s packet gap and tone at 2.5 s.
        // Drop the packets after encoding so the gap survives on FFmpeg 8.0.1.
        let gapped = dir.path().join("gapped.mkv");
        let made = Command::new(&ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args(["-f", "lavfi", "-i", "anullsrc=r=48000:cl=mono:d=5"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "aevalsrc='if(between(t,2.5,3.0),0.5*sin(2*PI*440*t),0)':s=48000:c=mono:d=5",
            ])
            .args([
                "-map",
                "0:a",
                "-map",
                "1:a",
                "-c:a",
                "flac",
                "-frame_size:a:1",
                "1024",
                "-bsf:a:1",
                "noise=drop='gte(pts*tb,1)*lt(pts*tb,2)'",
            ])
            .arg(&gapped)
            .status()
            .unwrap();
        assert!(made.success());

        let probed_gap = probe_tracks(&ffprobe, &gapped, &cancel).unwrap();
        // From 0.0 s: tone stays at 2.5 s (internal gap preserved).
        let from_zero = render_graph(
            &gapped,
            &probed_gap.tracks,
            0.0,
            Some(4.0),
            probed_gap.duration_s,
            probed_gap.start_time_s,
            1.0,
        );
        let onset0 = first_tone_s(&from_zero).expect("tone present from 0.0 s");
        assert!(
            (onset0 - 2.50).abs() < 0.03,
            "expected tone near 2.50 s with gap preserved, got {onset0:.4} s"
        );

        // Seeking inside the gap (1.5..3.5 s): tone lands at 1.0 s (shared origin preserved).
        let mid_gap = render_graph(
            &gapped,
            &probed_gap.tracks,
            1.5,
            Some(3.5),
            probed_gap.duration_s,
            probed_gap.start_time_s,
            1.0,
        );
        let onset_mid = first_tone_s(&mid_gap).expect("tone present when seeking inside gap");
        assert!(
            (onset_mid - 1.00).abs() < 0.03,
            "expected tone near 1.00 s when seeking to 1.5 s inside gap, got {onset_mid:.4} s"
        );
    }

    #[test]
    fn missing_ffplay_is_unsupported_and_idle() {
        let mut player = FfplayPlayer::with_binaries(None, None);
        assert!(!player.can_play_natively(Path::new("/nonexistent.m4a")));
        let err = player.prepare(Path::new("/nonexistent.m4a")).unwrap_err();
        assert_eq!(err.code(), "unsupported");
        let err = player
            .play(Path::new("/nonexistent.m4a"), 0.0, None)
            .unwrap_err();
        assert_eq!(err.code(), "unsupported");
        assert_eq!(player.poll(), PlayerState::Stopped);
        assert_eq!(player.position_s(), None);
        assert!(player.play(Path::new("/unused"), f64::NAN, None).is_err());
        assert!(player.play(Path::new("/unused"), 2.0, Some(1.0)).is_err());
    }

    #[test]
    fn probe_output_is_parsed_strictly() {
        let probed =
            parse_probe(br#"{"streams":[{"index":1},{"index":2}],"format":{"duration":"12.5"}}"#)
                .unwrap();
        assert_eq!(probed.tracks, [1, 2]);
        assert_eq!(probed.duration_s, Some(12.5));
        let unknown_length =
            parse_probe(br#"{"streams":[{"index":0}],"format":{"duration":"N/A"}}"#).unwrap();
        assert_eq!(unknown_length.duration_s, None);
        assert_eq!(parse_probe(b"").unwrap_err().code(), "decode");
        assert_eq!(
            parse_probe(br#"{"streams":[],"format":{}}"#)
                .unwrap_err()
                .code(),
            "decode"
        );
        assert_eq!(
            parse_probe(br#"{"streams":[{"index":"x"}]}"#)
                .unwrap_err()
                .code(),
            "decode"
        );
    }

    #[test]
    fn missing_file_fails_preparation_off_the_ui_loop() {
        let mut player = FfplayPlayer::with_binaries(
            Some(PathBuf::from("/unused/ffplay")),
            Some(PathBuf::from("/unused/ffprobe")),
        );
        let dir = tempfile::tempdir().unwrap();
        // Preparing does no file I/O; running it reports the missing file.
        let preparation = player.prepare(&dir.path().join("gone.m4a")).unwrap();
        assert_eq!(preparation.run().unwrap_err().code(), "not_found");
        let preparation = player.prepare(dir.path()).unwrap();
        assert_eq!(preparation.run().unwrap_err().code(), "invalid_input");
        assert!(!player.is_playing());
    }

    #[test]
    fn stop_cancels_the_pending_preparation() {
        let mut player = FfplayPlayer::with_binaries(
            Some(PathBuf::from("/unused/ffplay")),
            Some(PathBuf::from("/unused/ffprobe")),
        );
        let preparation = player.prepare(Path::new("/a.m4a")).unwrap();
        let cancel = preparation.cancel_handle();
        player.stop();
        assert!(cancel.is_cancelled());
        let preparation = player.prepare(Path::new("/b.m4a")).unwrap();
        let cancel = preparation.cancel_handle();
        drop(player);
        assert!(cancel.is_cancelled());
        assert_eq!(
            preparation.run().unwrap_err().code(),
            crate::player::PLAYBACK_CANCELLED
        );
    }

    #[test]
    fn superseded_preparation_is_refused() {
        // Probes without ffprobe through the request bookkeeping, as
        // `prepare` would with one.
        let mut player = FfplayPlayer::with_binaries(None, None);
        let first = player.requests.begin(
            Path::new("/a.m4a"),
            PREPARE_TIMEOUT,
            Box::new(|_: &Path, _: &AtomicBool| {
                Ok(ProbedPlayback {
                    tracks: vec![0],
                    duration_s: Some(2.0),
                    ..Default::default()
                })
            }),
        );
        let prepared = first.run().unwrap();
        player.stop();
        assert_eq!(
            player
                .play_prepared(prepared, 0.0, None)
                .unwrap_err()
                .code(),
            PLAYBACK_SUPERSEDED
        );
        assert_eq!(player.poll(), PlayerState::Stopped);
    }

    #[test]
    fn prepared_playback_validates_range_before_anything_changes() {
        let mut player = FfplayPlayer::with_binaries(None, None);
        let prepared = player
            .requests
            .begin(
                Path::new("/a.m4a"),
                PREPARE_TIMEOUT,
                Box::new(|_: &Path, _: &AtomicBool| {
                    Ok(ProbedPlayback {
                        tracks: vec![0],
                        duration_s: None,
                        ..Default::default()
                    })
                }),
            )
            .run()
            .unwrap();
        assert_eq!(
            player
                .play_prepared(prepared, 1.0, Some(0.5))
                .unwrap_err()
                .code(),
            "invalid_input"
        );
        // The refused range left the request pending.
        assert!(player.requests.is_pending());
    }

    #[test]
    fn eof_position_is_capped_at_the_known_length() {
        let current = Current {
            path: PathBuf::from("/a.m4a"),
            cache: None,
            tracks: vec![0],
            end_s: None,
            duration_s: Some(2.0),
            start_time_s: None,
            rate: 1.0,
            state: Playback::Paused { at_s: 2.4 },
        };
        assert_eq!(current.position_s(), 2.0);
        let current = Current {
            end_s: Some(1.5),
            ..current
        };
        assert_eq!(current.position_s(), 1.5);
    }

    /// ffplay may take longer to start than a short clip lasts: the clip ends
    /// when ffplay exits, and only a child stuck well past it is stopped.
    #[test]
    fn a_clip_ends_when_ffplay_exits_not_when_its_length_has_passed() {
        let playing = |since: Duration| {
            let mut child = sleeper();
            let stdin = child.stdin.take();
            let mut player = FfplayPlayer::with_binaries(None, None);
            player.current = Some(Current {
                path: PathBuf::from("/a.m4a"),
                cache: None,
                tracks: vec![0],
                end_s: Some(1.3),
                duration_s: None,
                start_time_s: None,
                rate: 1.0,
                state: Playback::Running {
                    child,
                    from_s: 1.0,
                    started: Instant::now().checked_sub(since).unwrap(),
                },
            });
            (player, stdin)
        };
        let (mut player, stdin) = playing(Duration::from_secs(1));
        assert_eq!(player.poll(), PlayerState::Playing { position_s: 1.3 });
        drop(stdin); // the child exits, as ffplay does at the clip's end
        let until = Instant::now() + REAP_TIMEOUT;
        let mut state = player.poll();
        while matches!(state, PlayerState::Playing { .. }) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
            state = player.poll();
        }
        assert_eq!(state, PlayerState::Finished { position_s: 1.3 });

        let (mut player, _stdin) = playing(CLIP_END_GRACE + Duration::from_secs(1));
        assert!(matches!(player.poll(), PlayerState::Failed { .. }));
        assert_eq!(player.poll(), PlayerState::Stopped);
    }

    #[test]
    fn stopping_never_waits_and_the_reaper_collects_the_child() {
        let child = sleeper();
        let started = Instant::now();
        assert_eq!(kill_and_reap(child), None);
        assert!(started.elapsed() < Duration::from_secs(1));

        let mut children = vec![(sleeper(), Instant::now() + REAP_TIMEOUT)];
        children[0].0.kill().unwrap();
        let until = Instant::now() + REAP_TIMEOUT;
        while !children.is_empty() && Instant::now() < until {
            reap_ready(&mut children, Instant::now());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(children.is_empty());
    }

    #[test]
    fn reaping_gives_up_after_its_deadline() {
        let mut child = sleeper();
        // Keep stdin open while `reap_ready` tests giving up on a live child;
        // dropping `_keep_alive` closes stdin so the helper exits cleanly.
        let _keep_alive = child.stdin.take();
        let pid = child.id();
        let mut children = vec![(child, Instant::now())];
        reap_ready(&mut children, Instant::now() + Duration::from_millis(1));
        assert!(children.is_empty(), "pid {pid} still tracked");
    }

    #[test]
    fn failed_stop_is_reported_once() {
        let mut player = FfplayPlayer::with_binaries(None, None);
        player.stop_failure = Some("could not stop ffplay (process 1): denied".into());
        assert_eq!(
            player.poll(),
            PlayerState::Failed {
                message: "could not stop ffplay (process 1): denied".into()
            }
        );
        assert_eq!(player.poll(), PlayerState::Stopped);
    }

    #[test]
    #[cfg(unix)]
    fn r55_ffplay_probes_cache_fd_once_and_requires_input_support() {
        use std::fs;

        for (input, supported) in [("file", false), ("fd", true)] {
            let dir = tempfile::tempdir().unwrap();
            let fake = dir.path().join("ffplay");
            let calls = dir.path().join("probes");
            let wav = dir.path().join("cache.wav");
            fs::write(&wav, b"synthetic audio").unwrap();
            crate::fakes::write_script(
                &fake,
                format!(
                    "#!/bin/sh\ncase \"$*\" in\n\
                     *-protocols*) echo probe >> '{}'; printf 'Input:\\r\\n  {input}\\r\\nOutput:\\r\\n  fd\\r\\n';;\n\
                     *-show_entries*) echo '{{\"streams\":[{{\"index\":0}}]}}';;\n\
                     esac\n",
                    calls.display()
                ),
            );
            let mut player = FfplayPlayer::with_binaries(Some(fake.clone()), Some(fake));
            player.cache_fd = Some(Arc::default());
            for _ in 0..2 {
                player.prepare(&wav).unwrap().run().unwrap();
            }
            let played = player.spawn(
                &wav,
                &[0],
                Some(File::open(&wav).unwrap()),
                0.,
                None,
                None,
                None,
                1.,
            );
            if supported {
                assert!(played.unwrap().wait().unwrap().success());
            } else {
                let error = played.unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("doesn’t support the fd protocol"),
                    "{error}"
                );
            }
            assert_eq!(fs::read_to_string(calls).unwrap(), "probe\n");
        }
    }
}
