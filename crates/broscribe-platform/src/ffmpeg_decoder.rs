//! Fallback decoder through `ffprobe`/`ffmpeg` subprocesses.
//!
//! `ffprobe` reports the first audio stream's sample rate and channel count
//! before decoding; `ffmpeg` then streams that stream as interleaved
//! `f32le` at the probed rate and channel count, and this module averages the
//! channels to mono, the same downmix the symphonia decoder applies (ffmpeg's
//! own `-ac 1` scales correlated stereo by 1/√2 per channel, so the same file
//! would come out louder than through symphonia).

use std::ffi::OsString;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;

use crate::media::{MAX_INJECTED_SILENCE_S, MAX_PLAUSIBLE_DURATION_S};
use crate::symphonia_decoder::parse_media_date;
use crate::{Error, MediaDecoder, MediaInfo, PcmSink, Result};

/// Folders searched after `PATH` (Homebrew on Apple silicon and Intel).
pub const EXTRA_BIN_DIRS: [&str; 2] = ["/opt/homebrew/bin", "/usr/local/bin"];

/// Bytes read from ffmpeg's stdout per chunk.
const READ_CHUNK: usize = 64 * 1024;
/// Most of ffmpeg's stderr kept for error messages.
const STDERR_TAIL: usize = 4 * 1024;

/// What [`parse_probe`] reads, so that an unrelated comment or cover never
/// reaches memory.
const PROBE_ENTRIES: &str = "stream=codec_type,sample_rate,channels,duration\
    :stream_tags=creation_time,language,title,handler_name\
    :format=format_name,duration:format_tags=creation_time";
/// ffprobe reads a file's headers; a slow network folder may need a while.
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const PROBE_MAX_OUTPUT: usize = 1 << 20;

/// Hard stdout safety ceiling (24 hours) when container duration is absent or
/// implausibly large, independent of stderr log flushing.
const MAX_UNKNOWN_DURATION_DECODE_S: f64 = 24.0 * 3600.0;

/// Drains `reader` through EOF and returns at most the last `cap` bytes,
/// bounding intermediate buffering to at most `2 * cap + 8 KiB` so noisy
/// subprocesses cannot grow memory without bound.
pub(crate) fn drain_tail(mut reader: impl Read, cap: usize) -> Vec<u8> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8 * 1024];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) if cap > 0 => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > cap.saturating_mul(2) {
                    let drop = buf.len() - cap;
                    buf.drain(..drop);
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if buf.len() > cap {
        let drop = buf.len() - cap;
        buf.drain(..drop);
    }
    buf
}

#[derive(Default)]
struct SwrCounters {
    silence: AtomicU64,
    discarded: AtomicU64,
    max_discard_step: AtomicU64,
    budget_exceeded: AtomicBool,
}

fn fresh_sync_nonce() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let a = RandomState::new().build_hasher().finish();
    let b = RandomState::new().build_hasher().finish();
    format!("{a:016x}{b:016x}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwrEvent {
    AddedSilence(u64),
    Discarded(u64),
}

/// Strips a single FFmpeg AVClass context prefix `[Name @ <hex>] ` at column 0
/// (accepting both Unix `0x...` and Windows MSVC `0000...` `%p` pointers).
fn strip_av_context<'a>(s: &'a str, expected_name: Option<&str>) -> Option<&'a str> {
    let rest = s.strip_prefix('[')?;
    let (name, rest) = rest.split_once(" @ ")?;
    if let Some(expected) = expected_name {
        if name != expected {
            return None;
        }
    } else if name.is_empty()
        || !name.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'#' | b'/' | b':' | b'.')
        })
    {
        return None;
    }
    let (addr, rest) = rest.split_once("] ")?;
    let hex = addr
        .strip_prefix("0x")
        .or_else(|| addr.strip_prefix("0X"))
        .unwrap_or(addr);
    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(rest)
}

/// Strictly matches FFmpeg `-v repeat+level+verbose` libswresample log records
/// anchored at column 0 so `[info]` metadata tags can never spoof loss counts.
fn parse_swr_line(line: &str) -> Option<SwrEvent> {
    let after_swr = if let Some(after_swr) = strip_av_context(line, Some("SWR")) {
        after_swr
    } else {
        let after_filter = strip_av_context(line, None)?;
        strip_av_context(after_filter, Some("SWR"))?
    };
    let msg = after_swr.strip_prefix("[verbose] ")?;
    if let Some(count) = msg
        .strip_prefix("adding ")
        .and_then(|s| s.strip_suffix(" audio samples of silence"))
    {
        return count.parse::<u64>().ok().map(SwrEvent::AddedSilence);
    }
    if let Some(count) = msg
        .strip_prefix("discarding ")
        .and_then(|s| s.strip_suffix(" audio samples"))
    {
        return count.parse::<u64>().ok().map(SwrEvent::Discarded);
    }
    None
}

/// Extracts the FFmpeg `+level` tag after zero or more `[Class @ addr] `
/// prefixes. Untagged lines (such as multi-line metadata continuations or OS
/// loader messages) return `None`.
fn ffmpeg_log_level(mut line: &str) -> Option<&'static str> {
    while let Some(rest) = strip_av_context(line, None) {
        line = rest;
    }
    [
        "panic", "fatal", "error", "warning", "info", "verbose", "debug",
    ]
    .into_iter()
    .find(|&tag| {
        line.strip_prefix('[')
            .and_then(|s| s.strip_prefix(tag))
            .is_some_and(|s| s.starts_with("] "))
    })
}

fn push_bounded(buf: &mut Vec<u8>, line: &[u8], cap: usize) {
    if cap == 0 || line.is_empty() {
        return;
    }
    if !buf.is_empty() {
        buf.push(b'\n');
    }
    buf.extend_from_slice(line);
    if buf.len() > cap.saturating_mul(2) {
        let drop = buf.len() - cap;
        buf.drain(..drop);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StderrPhase {
    BeforeInputDump,
    InputDump,
    AfterOutputSync,
}

/// Drains FFmpeg `-v repeat+level+verbose` stderr through EOF.
///
/// Any lines emitted while `av_dump_format` prints `Input #0` (which includes
/// untrusted container/stream metadata keys and values, including multiline
/// Matroska tag keys) are ignored completely until the per-invocation random
/// `broscribe_sync` nonce appears in `Output #0` (with `-map_metadata -1` and
/// `-map_metadata:s:a -1`). Only lines after that nonce update SWR counters or
/// trigger `on_budget_exceeded` (killing FFmpeg immediately before it expands
/// a multi-hour jump), and only error lines outside `InputDump` reach the
/// returned diagnostic tail.
fn drain_ffmpeg_stderr(
    mut reader: impl Read,
    cap: usize,
    sync_nonce: &str,
    silence_budget: u64,
    counters: &SwrCounters,
    on_budget_exceeded: impl Fn(),
) -> Vec<u8> {
    let mut error_tail = Vec::new();
    let mut untagged_tail = Vec::new();
    let mut line = Vec::new();
    let mut chunk = [0u8; 8 * 1024];
    let mut phase = StderrPhase::BeforeInputDump;
    let mut saw_ffmpeg_tag = false;
    let mut last_level: Option<&'static str> = None;
    let nonce_suffix = format!(": {sync_nonce}");

    let mut process_line = |raw: &[u8]| {
        let Ok(text) = std::str::from_utf8(raw) else {
            return;
        };
        let trimmed = text.trim_end_matches('\r');
        match phase {
            StderrPhase::BeforeInputDump => {
                if trimmed.starts_with("[info] Input #0, ") {
                    phase = StderrPhase::InputDump;
                    saw_ffmpeg_tag = true;
                    return;
                }
                let detected = ffmpeg_log_level(trimmed);
                if let Some(level) = detected {
                    saw_ffmpeg_tag = true;
                    last_level = Some(level);
                }
                match detected.or(last_level) {
                    Some("panic" | "fatal" | "error") => {
                        push_bounded(&mut error_tail, trimmed.as_bytes(), cap);
                    }
                    None if !saw_ffmpeg_tag => {
                        push_bounded(&mut untagged_tail, trimmed.as_bytes(), cap);
                    }
                    _ => {}
                }
            }
            StderrPhase::InputDump => {
                if trimmed.starts_with("[info] ")
                    && trimmed.contains("broscribe_sync")
                    && trimmed.ends_with(&nonce_suffix)
                {
                    phase = StderrPhase::AfterOutputSync;
                    last_level = Some("info");
                }
            }
            StderrPhase::AfterOutputSync => {
                if let Some(event) = parse_swr_line(trimmed) {
                    match event {
                        SwrEvent::AddedSilence(n) => {
                            let total = counters
                                .silence
                                .fetch_add(n, Ordering::AcqRel)
                                .saturating_add(n);
                            if total > silence_budget
                                && !counters.budget_exceeded.swap(true, Ordering::AcqRel)
                            {
                                on_budget_exceeded();
                            }
                        }
                        SwrEvent::Discarded(n) => {
                            counters.discarded.fetch_add(n, Ordering::Release);
                            counters.max_discard_step.fetch_max(n, Ordering::Release);
                        }
                    }
                }
                let detected = ffmpeg_log_level(trimmed);
                if let Some(level) = detected {
                    last_level = Some(level);
                }
                if matches!(detected.or(last_level), Some("panic" | "fatal" | "error")) {
                    push_bounded(&mut error_tail, trimmed.as_bytes(), cap);
                }
            }
        }
    };

    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                for &b in &chunk[..n] {
                    if b == b'\n' || b == b'\r' {
                        if !line.is_empty() {
                            process_line(&line);
                            line.clear();
                        }
                    } else if line.len() < 512 {
                        line.push(b);
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if !line.is_empty() {
        process_line(&line);
    }
    let mut out = if !error_tail.is_empty() {
        error_tail
    } else {
        untagged_tail
    };
    if out.len() > cap {
        let drop = out.len() - cap;
        out.drain(..drop);
    }
    out
}

/// Upper bound on plausible declared track frames (+ 1 s) when validating
/// silence jumps, guarded against huge/corrupt `duration_s` values.
fn declared_max_frames(duration_s: Option<f64>, rate: u32) -> Option<u64> {
    let dur =
        duration_s.filter(|d| d.is_finite() && *d >= 0.0 && *d <= MAX_PLAUSIBLE_DURATION_S)?;
    let max = (dur * f64::from(rate)).ceil() + f64::from(rate);
    (max.is_finite() && max <= u64::MAX as f64).then_some(max as u64)
}

#[derive(Clone, Copy)]
struct DecodeBounds {
    declared_max: Option<u64>,
    /// Maximum cumulative silence allowed before aborting the child:
    /// `declared_max` when a plausible declared duration exists (permitting
    /// long muted tracks inside long recordings), or `MAX_INJECTED_SILENCE_S`
    /// (300 s) when container duration is absent or implausible.
    silence_budget: u64,
    /// Stdout frame safety ceiling independent of stderr and header duration
    /// (24 hours), so valid continuous files with short headers never fail.
    hard_limit: u64,
}

impl DecodeBounds {
    fn new(duration_s: Option<f64>, rate: u32) -> Self {
        let declared_max = declared_max_frames(duration_s, rate);
        let fallback_budget = (MAX_INJECTED_SILENCE_S as u64).saturating_mul(u64::from(rate));
        let silence_budget = declared_max.unwrap_or(fallback_budget);
        let hard_limit = (MAX_UNKNOWN_DURATION_DECODE_S as u64).saturating_mul(u64::from(rate));
        Self {
            declared_max,
            silence_budget,
            hard_limit,
        }
    }

    /// Monotonic safety check run on each stdout chunk in `pump()`: never
    /// applies the final-length short-header inference to partial totals.
    fn check_chunk(self, frames: u64, budget_exceeded: bool) -> Result<()> {
        if budget_exceeded {
            return Err(Error::Decode(
                "decoded audio discontinuity exceeds silence budget".into(),
            ));
        }
        if frames > self.hard_limit {
            return Err(Error::Decode(
                "decoded audio exceeds safe output frame bound".into(),
            ));
        }
        Ok(())
    }

    /// Final check run at EOF once both stdout and stderr have drained.
    fn check_final(self, frames: u64, lost: u64) -> Result<()> {
        if lost > self.silence_budget {
            return Err(Error::Decode(format!(
                "decoded audio discontinuity ({lost} frames) exceeds silence budget"
            )));
        }
        // Reject only when injected silence is what pushed final output past
        // declared duration + 1 s (not when a continuous file simply has a
        // slightly short container header).
        if lost > 0
            && let Some(limit) = self.declared_max
            && frames > limit
            && frames.saturating_sub(lost) <= limit
        {
            return Err(Error::Decode(
                "decoded audio jumps past the declared track duration".into(),
            ));
        }
        if frames > self.hard_limit {
            return Err(Error::Decode(
                "decoded audio exceeds safe output frame bound".into(),
            ));
        }
        Ok(())
    }
}

/// Whether libswresample sample discarding is material loss (a single step
/// exceeding 0.5 s, or cumulative discards exceeding both 0.5 s and 1% of
/// decoded audio) rather than slow clock drift over a long recording.
fn is_material_discard(discarded: u64, max_step: u64, frames: u64, rate: u32) -> bool {
    let half_sec = u64::from(rate) / 2;
    max_step > half_sec || (discarded > half_sec && discarded.saturating_mul(100) > frames.max(1))
}

type BinaryPair = (Option<PathBuf>, Option<PathBuf>);
type BinaryLocator = fn() -> BinaryPair;

#[derive(Clone, Debug)]
pub struct FfmpegDecoder {
    resolved: OnceLock<BinaryPair>,
    locator: Option<BinaryLocator>,
}

impl Default for FfmpegDecoder {
    fn default() -> Self {
        Self::with_binaries(None, None)
    }
}

fn default_locate_binaries() -> BinaryPair {
    (find_binary("ffmpeg"), find_binary("ffprobe"))
}

impl FfmpegDecoder {
    pub const NAME: &'static str = "ffmpeg";

    /// Lazily finds `ffmpeg` and `ffprobe` in `PATH`, then in
    /// [`EXTRA_BIN_DIRS`], on the first availability check or decode attempt
    /// so non-audio CLI commands never traverse `PATH` at startup.
    pub fn locate() -> Self {
        Self::locate_with(default_locate_binaries)
    }

    /// Lazily resolves `(ffmpeg, ffprobe)` with a platform-supplied finder.
    pub fn locate_with(locator: BinaryLocator) -> Self {
        Self {
            resolved: OnceLock::new(),
            locator: Some(locator),
        }
    }

    /// Uses the given binaries (`None` = not installed).
    pub fn with_binaries(ffmpeg: Option<PathBuf>, ffprobe: Option<PathBuf>) -> Self {
        let resolved = OnceLock::new();
        let _ = resolved.set((ffmpeg, ffprobe));
        Self {
            resolved,
            locator: None,
        }
    }

    fn pair(&self) -> &BinaryPair {
        self.resolved
            .get_or_init(|| self.locator.map_or((None, None), |locate| locate()))
    }

    /// Both `ffmpeg` and `ffprobe` were found.
    pub fn is_available(&self) -> bool {
        let (ffmpeg, ffprobe) = self.pair();
        ffmpeg.is_some() && ffprobe.is_some()
    }

    pub fn ffmpeg_path(&self) -> Option<&Path> {
        self.pair().0.as_deref()
    }

    fn binaries(&self) -> Result<(&Path, &Path)> {
        match self.pair() {
            (Some(ffmpeg), Some(ffprobe)) => Ok((ffmpeg, ffprobe)),
            _ => Err(Error::Unsupported(
                "ffmpeg and ffprobe are not installed".into(),
            )),
        }
    }

    /// `MediaInfo` for the `index`-th audio stream.
    fn probe_track(&self, path: &Path, index: usize) -> Result<MediaInfo> {
        let (_, ffprobe) = self.binaries()?;
        let output = crate::bounded::capture(
            Command::new(ffprobe)
                .args(["-v", "error", "-print_format", "json"])
                .args(["-select_streams", "a", "-show_entries", PROBE_ENTRIES])
                .arg(file_url(path)),
            PROBE_TIMEOUT,
            PROBE_MAX_OUTPUT,
            None,
            true,
            Stdio::null(),
        )
        .map_err(|e| match e {
            Error::Io { context, source } => {
                Error::io(format!("{}: ffprobe: {context}", path.display()), source)
            }
            Error::Decode(why) => Error::Decode(format!("{}: ffprobe: {why}", path.display())),
            e => e,
        })?;
        if !output.status.success() {
            return Err(Error::Decode(format!(
                "{}: ffprobe failed ({}): {}",
                path.display(),
                output.status,
                tail(&output.stderr)
            )));
        }
        let json = String::from_utf8_lossy(&output.stdout);
        parse_probe(&json, path, index)
    }
}

impl MediaDecoder for FfmpegDecoder {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn is_available(&self) -> bool {
        FfmpegDecoder::is_available(self)
    }

    fn probe(&self, path: &Path) -> Result<MediaInfo> {
        FfmpegDecoder::probe_track(self, path, 0)
    }

    fn probe_track(&self, path: &Path, index: usize) -> Result<MediaInfo> {
        FfmpegDecoder::probe_track(self, path, index)
    }

    fn decode(&self, path: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
        self.decode_track(path, 0, sink)
    }

    fn decode_track(&self, path: &Path, index: usize, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
        let (ffmpeg, _) = self.binaries()?;
        let mut info = self.probe_track(path, index)?;
        let rate = info.sample_rate;
        let channels = info.channels.max(1);

        let sync_nonce = fresh_sync_nonce();
        let mut command = Command::new(ffmpeg);
        crate::bounded::hide_console_window(&mut command);
        let mut child = command
            .env_remove("AV_LOG_FORCE_COLOR")
            .env_remove("AV_LOG_FORCE_256COLOR")
            .env("AV_LOG_FORCE_NOCOLOR", "1")
            .env("NO_COLOR", "1")
            .args([
                "-nostdin",
                "-nostats",
                "-hide_banner",
                "-v",
                "repeat+level+verbose",
                "-i",
            ])
            .arg(file_url(path))
            .arg("-map")
            .arg(format!("0:a:{index}"))
            // Strip all container and stream metadata from `Output #0` and emit
            // a fresh unpredictable per-run nonce so stderr parsing ignores all
            // untrusted `Input #0` metadata (including multiline Matroska keys).
            .args([
                "-map_metadata",
                "-1",
                "-map_metadata:s:a",
                "-1",
                "-metadata",
            ])
            .arg(format!("broscribe_sync={sync_nonce}"))
            // Preserve internal packet gaps > 100 ms (FFmpeg's default
            // `min_hard_comp=0.1`) without `first_pts=0` (keeping leading
            // offsets unpadded) and without hard-trimming small 2..10 ms
            // container jitter or overlaps.
            .args(["-af", "aresample=async=1:min_hard_comp=0.1"])
            .arg("-ac")
            .arg(channels.to_string())
            .arg("-ar")
            .arg(rate.to_string())
            .args(["-f", "f32le", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::io(format!("running {}", ffmpeg.display()), e))?;

        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Internal("ffmpeg stdout not captured".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| Error::Internal("ffmpeg stderr not captured".into()))?;
        let bounds = DecodeBounds::new(info.duration_s, rate);
        let child = Arc::new(Mutex::new(child));
        // Drained on its own thread so a chatty ffmpeg never blocks on a full pipe,
        // keeping only sanitized error lines outside `Input #0` while counting
        // `aresample` silence/discard events and killing FFmpeg immediately if
        // injected silence crosses the active budget before expansion completes.
        let counters = Arc::new(SwrCounters::default());
        let counters_for_stderr = Arc::clone(&counters);
        let child_for_stderr = Arc::clone(&child);
        let stderr_reader = std::thread::spawn(move || {
            drain_ffmpeg_stderr(
                stderr,
                STDERR_TAIL,
                &sync_nonce,
                bounds.silence_budget,
                &counters_for_stderr,
                || {
                    if let Ok(mut guard) = child_for_stderr.lock() {
                        let _ = guard.kill();
                    }
                },
            )
        });

        let hint_frames = info
            .duration_s
            .filter(|d| d.is_finite() && *d > 0.0 && *d <= MAX_PLAUSIBLE_DURATION_S)
            .map(|dur| (dur * f64::from(rate)).ceil().min(usize::MAX as f64) as usize);
        let mut formatted = false;
        let pumped = pump(
            &mut stdout,
            channels,
            rate,
            hint_frames,
            bounds,
            &counters,
            sink,
            &mut formatted,
        );
        if pumped.is_err()
            && let Ok(mut guard) = child.lock()
        {
            let _ = guard.kill();
        }
        drop(stdout);
        // Join `stderr_reader` BEFORE locking `child` for `wait()` so the
        // stderr thread can never block on `child.lock()` while trying to kill.
        let stderr = stderr_reader.join().unwrap_or_default();
        let status = child.lock().unwrap_or_else(|e| e.into_inner()).wait();
        let frames = pumped?;
        if counters.budget_exceeded.load(Ordering::Acquire) {
            return Err(Error::Decode(format!(
                "{}: decoded audio discontinuity exceeds silence budget",
                path.display()
            )));
        }
        let status =
            status.map_err(|e| Error::io(format!("waiting for {}", ffmpeg.display()), e))?;
        if !status.success() {
            let detail = tail(&stderr);
            return Err(Error::Decode(if detail.is_empty() {
                format!("{}: ffmpeg failed ({status})", path.display())
            } else {
                format!("{}: ffmpeg failed ({status}): {detail}", path.display())
            }));
        }
        let lost = counters.silence.load(Ordering::Acquire);
        bounds.check_final(frames, lost).map_err(|e| match e {
            Error::Decode(msg) => Error::Decode(format!("{}: {msg}", path.display())),
            other => other,
        })?;
        let discarded = counters.discarded.load(Ordering::Acquire);
        let max_discard_step = counters.max_discard_step.load(Ordering::Acquire);
        if is_material_discard(discarded, max_discard_step, frames, rate) {
            return Err(Error::Decode(format!(
                "{}: ffmpeg resampler discarded {discarded} audio samples",
                path.display()
            )));
        } else if discarded > 0 {
            tracing::warn!(
                discarded_frames = discarded,
                max_discard_step,
                sample_rate = rate,
                "ffmpeg resampler discarded overlapping audio samples"
            );
        }
        if !formatted {
            sink.format(rate)?;
        }
        if lost > 0 {
            sink.lost(lost);
        }
        // Keep the container's own duration so callers can detect short or
        // mismatched decodes; only fill it when the container had none.
        if info.duration_s.is_none() {
            info.duration_s = Some(frames as f64 / f64::from(rate));
        }
        Ok(info)
    }
}

/// Reads interleaved f32le frames of `channels` channels from `reader` until
/// EOF, emitting them as mono (channel average) chunks. Calls `sink.format`
/// before the first samples and sets `formatted`. Returns the frame count.
#[allow(clippy::too_many_arguments)]
fn pump(
    reader: &mut dyn Read,
    channels: u16,
    rate: u32,
    hint_frames: Option<usize>,
    bounds: DecodeBounds,
    counters: &SwrCounters,
    sink: &mut dyn PcmSink,
    formatted: &mut bool,
) -> Result<u64> {
    let channels = usize::from(channels.max(1));
    let frame_bytes = 4 * channels;
    let scale = 1.0 / channels as f32;
    let mut buf = vec![0u8; READ_CHUNK];
    let mut mono = Vec::with_capacity(READ_CHUNK / frame_bytes);
    let mut pending = 0;
    let mut frames = 0u64;
    loop {
        let n = match reader.read(&mut buf[pending..]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(Error::io("reading ffmpeg output", e)),
        };
        let total = pending + n;
        let whole = total - total % frame_bytes;
        mono.clear();
        mono.extend(buf[..whole].chunks_exact(frame_bytes).map(|frame| {
            frame
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .sum::<f32>()
                * scale
        }));
        if !mono.is_empty() {
            if !*formatted {
                sink.format(rate)?;
                if let Some(hint) = hint_frames {
                    sink.reserve_hint(hint);
                }
                *formatted = true;
            }
            frames = frames.saturating_add(mono.len() as u64);
            bounds.check_chunk(frames, counters.budget_exceeded.load(Ordering::Acquire))?;
            sink.samples(&mono)?;
        }
        buf.copy_within(whole..total, 0);
        pending = total - whole;
    }
    Ok(frames)
}

/// `MediaInfo` for the `index`-th audio stream of an ffprobe JSON report with
/// [`PROBE_ENTRIES`].
fn parse_probe(json: &str, path: &Path, index: usize) -> Result<MediaInfo> {
    let bad = |what: &str| Error::Decode(format!("{}: ffprobe {what}", path.display()));
    let v: Value = serde_json::from_str(json).map_err(|e| bad(&format!("output: {e}")))?;
    let audio: Vec<&Value> = v["streams"]
        .as_array()
        .map(|s| {
            s.iter()
                .filter(|s| s["codec_type"].as_str() == Some("audio"))
                .collect()
        })
        .unwrap_or_default();
    let stream = audio
        .get(index)
        .ok_or_else(|| Error::Decode(format!("{}: no audio stream {index}", path.display())))?;
    let sample_rate = number(&stream["sample_rate"])
        .and_then(|r| u32::try_from(r as u64).ok())
        .filter(|r| *r > 0)
        .ok_or_else(|| bad("reports no sample rate for the audio stream"))?;
    let channels = number(&stream["channels"])
        .and_then(|c| u16::try_from(c as u64).ok())
        .filter(|c| *c > 0)
        .ok_or_else(|| bad("reports no channel count for the audio stream"))?;
    let format = &v["format"];
    let duration_s = number(&stream["duration"])
        .or_else(|| number(&format["duration"]))
        .filter(|d| d.is_finite() && *d >= 0.0);
    let created_at = [&format["tags"], &stream["tags"]]
        .into_iter()
        .filter_map(|tags| tags["creation_time"].as_str())
        .find_map(parse_media_date);
    let container = container_name(format["format_name"].as_str().unwrap_or(""));
    Ok(MediaInfo {
        sample_rate,
        channels,
        duration_s,
        created_at,
        audio_tracks: u32::try_from(audio.len()).unwrap_or(u32::MAX),
        container,
        tracks: audio
            .iter()
            .enumerate()
            .map(|(index, stream)| crate::TrackInfo {
                index,
                sample_rate: number(&stream["sample_rate"])
                    .and_then(|n| u32::try_from(n as u64).ok())
                    .unwrap_or(0),
                channels: number(&stream["channels"])
                    .and_then(|n| u16::try_from(n as u64).ok())
                    .unwrap_or(0),
                language: stream["tags"]["language"].as_str().map(str::to_owned),
                title: stream["tags"]["title"]
                    .as_str()
                    .or_else(|| stream["tags"]["handler_name"].as_str())
                    .map(str::to_owned),
            })
            .collect(),
    })
}

/// ffprobe prints most numbers as strings.
fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `mov,mp4,m4a,3gp,3g2,mj2` → `mp4`; otherwise the first listed name.
fn container_name(format_name: &str) -> String {
    if format_name.split(',').any(|n| n == "mp4") {
        return "mp4".into();
    }
    format_name.split(',').next().unwrap_or("").to_string()
}

/// `file:` URL so names containing `:` are never taken for another protocol.
pub(crate) fn file_url(path: &Path) -> OsString {
    let mut url = OsString::from("file:");
    url.push(path.as_os_str());
    url
}

pub(crate) fn tail(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    let start = text.len().saturating_sub(STDERR_TAIL);
    let start = (start..=text.len())
        .find(|i| text.is_char_boundary(*i))
        .unwrap_or(text.len());
    text[start..].to_string()
}

pub(crate) fn find_binary(name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let path_dirs = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .unwrap_or_default();
    path_dirs
        .into_iter()
        .chain(EXTRA_BIN_DIRS.iter().map(PathBuf::from))
        .map(|dir| dir.join(&file))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakes::CollectSink;
    use crate::symphonia_decoder::test_audio::{peak, write_sine_wav};

    const PROBE_JSON: &str = r#"{
        "streams": [
            { "index": 0, "codec_type": "video", "codec_name": "h264" },
            { "index": 1, "codec_type": "audio", "codec_name": "aac",
              "sample_rate": "48000", "channels": 2, "duration": "12.500000",
              "tags": { "creation_time": "2025-06-01T09:30:00.000000Z", "language": "eng", "title": "mic" } },
            { "index": 2, "codec_type": "audio", "codec_name": "aac",
              "sample_rate": "44100", "channels": 1, "tags": { "language": "por", "title": "system" } }
        ],
        "format": { "format_name": "mov,mp4,m4a,3gp,3g2,mj2", "duration": "12.600000",
                    "tags": { "major_brand": "isom" } }
    }"#;

    #[test]
    fn parses_ffprobe_report() {
        let info = parse_probe(PROBE_JSON, Path::new("call.mp4"), 0).unwrap();
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.channels, 2);
        assert_eq!(info.audio_tracks, 2);
        assert_eq!(
            info.tracks,
            [
                crate::TrackInfo {
                    index: 0,
                    channels: 2,
                    sample_rate: 48_000,
                    language: Some("eng".into()),
                    title: Some("mic".into())
                },
                crate::TrackInfo {
                    index: 1,
                    channels: 1,
                    sample_rate: 44_100,
                    language: Some("por".into()),
                    title: Some("system".into())
                },
            ]
        );
        assert_eq!(info.container, "mp4");
        assert_eq!(info.duration_s, Some(12.5));
        assert_eq!(
            info.created_at.unwrap().to_rfc3339(),
            "2025-06-01T09:30:00+00:00"
        );

        let second = parse_probe(PROBE_JSON, Path::new("call.mp4"), 1).unwrap();
        assert_eq!(second.sample_rate, 44_100);
        assert_eq!(second.channels, 1);
        assert_eq!(second.duration_s, Some(12.6));
        assert_eq!(
            parse_probe(PROBE_JSON, Path::new("call.mp4"), 2)
                .unwrap_err()
                .code(),
            "decode"
        );

        let no_audio = r#"{"streams":[{"codec_type":"video"}],"format":{"format_name":"mov"}}"#;
        assert_eq!(
            parse_probe(no_audio, Path::new("x"), 0).unwrap_err().code(),
            "decode"
        );
        assert_eq!(container_name("wav"), "wav");
        assert_eq!(container_name("matroska,webm"), "matroska");
    }

    /// Hands out a few bytes per read so frames straddle read boundaries.
    struct Trickle<'a> {
        data: &'a [u8],
        step: usize,
    }

    impl Read for Trickle<'_> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let n = self.step.min(self.data.len()).min(out.len());
            out[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    #[test]
    fn pump_averages_channels_across_read_boundaries() {
        let frames: [[f32; 2]; 4] = [[1.0, 0.0], [0.5, 0.5], [-1.0, 0.0], [0.25, 0.75]];
        let bytes: Vec<u8> = frames
            .iter()
            .flatten()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let mut sink = CollectSink::default();
        let mut formatted = false;
        let mut reader = Trickle {
            data: &bytes,
            step: 3,
        };
        let counters = SwrCounters::default();
        let n = pump(
            &mut reader,
            2,
            48_000,
            Some(4),
            DecodeBounds::new(None, 48_000),
            &counters,
            &mut sink,
            &mut formatted,
        )
        .unwrap();
        assert_eq!(n, 4);
        assert!(formatted);
        assert_eq!(sink.format_calls, 1);
        assert_eq!(sink.sample_rate, Some(48_000));
        assert_eq!(sink.samples, vec![0.5, 0.5, -0.5, 0.5]);

        // Chunk-by-chunk pump crossing a short declared header (10 s -> limit 11 s)
        // after an early 1 s gap inside 12 s of real audio must succeed whether
        // stderr reported `lost` early OR delayed, never failing spuriously at the
        // 11.1 s crossing point.
        let short_bounds = DecodeBounds::new(Some(10.0), 48_000);
        for early_stderr in [true, false] {
            let chunk_frames = 16_384u64;
            let total_frames = 13 * 48_000u64;
            let mut seen = 0u64;
            while seen < total_frames {
                seen = (seen + chunk_frames).min(total_frames);
                let _reported_lost = if early_stderr && seen >= 2 * 48_000 {
                    48_000
                } else {
                    0
                };
                assert!(
                    short_bounds.check_chunk(seen, false).is_ok(),
                    "early_stderr={early_stderr}, seen={seen}"
                );
            }
            assert!(short_bounds.check_final(total_frames, 48_000).is_ok());
        }

        // A 6-minute muted gap inside a 1-hour declared recording must be allowed;
        // a jump pushed past 1 hour + 1 s by silence fails at final check.
        let hour_bounds = DecodeBounds::new(Some(3600.0), 48_000);
        assert!(hour_bounds.check_final(3600 * 48_000, 360 * 48_000).is_ok());
        assert_eq!(
            hour_bounds
                .check_final(3700 * 48_000, 200 * 48_000)
                .unwrap_err()
                .code(),
            "decode"
        );

        // Continuous audio (`lost == 0`) with an underestimated header duration
        // (e.g. raw ADTS AAC) stays allowed up to the 24-hour stdout ceiling.
        let short_aac = DecodeBounds::new(Some(60.0), 48_000);
        assert!(short_aac.check_chunk(3600 * 48_000, false).is_ok());
        assert!(short_aac.check_final(3600 * 48_000, 0).is_ok());
        assert_eq!(
            short_aac
                .check_chunk(short_aac.hard_limit + 1, false)
                .unwrap_err()
                .code(),
            "decode"
        );

        // Absent or huge duration_s still enforces the 300 s silence budget while
        // allowing long continuous audio without gaps.
        for dur in [None, Some(1e40)] {
            let b = DecodeBounds::new(dur, 48_000);
            assert_eq!(
                b.check_final(b.silence_budget + 1, b.silence_budget + 1)
                    .unwrap_err()
                    .code(),
                "decode"
            );
            assert!(b.check_chunk(b.silence_budget * 4, false).is_ok());
            assert!(b.check_final(b.silence_budget * 4, 0).is_ok());
        }

        // Slow clock drift (~56 ppm over 3 hours: 6 x 0.1 s = 0.6 s total) warns
        // without failing; a single >0.5 s step or >1% loss (>0.5 s) fails.
        assert!(!is_material_discard(
            28_800,
            4_800,
            3 * 3600 * 48_000,
            48_000
        ));
        assert!(is_material_discard(
            28_800,
            28_800,
            3 * 3600 * 48_000,
            48_000
        ));
        assert!(is_material_discard(35_840, 5_120, 108_160, 48_000));
    }

    #[test]
    fn missing_binaries_fail_before_emitting() {
        let ff = FfmpegDecoder::with_binaries(None, None);
        assert!(!ff.is_available());
        let mut sink = CollectSink::default();
        let err = ff.decode(Path::new("x.mp4"), &mut sink).unwrap_err();
        assert_eq!(err.code(), "unsupported");
        assert_eq!(sink.format_calls, 0);
        assert_eq!(
            ff.probe(Path::new("x.mp4")).unwrap_err().code(),
            "unsupported"
        );
    }

    /// Runs the real binaries; skipped when ffmpeg is not installed.
    #[test]
    fn decodes_48k_source_at_its_own_rate() {
        let ff = FfmpegDecoder::locate();
        if !ff.is_available() {
            eprintln!("skipping: ffmpeg/ffprobe not found");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        // A `:` in the name checks the `file:` prefix on Unix; `:` is invalid
        // in NTFS filenames on Windows.
        #[cfg(unix)]
        let path = dir.path().join("sine:48k.wav");
        #[cfg(not(unix))]
        let path = dir.path().join("sine-48k.wav");
        write_sine_wav(&path, 48_000, 2, 48_000, 440.0, 0.5);

        let info = ff.probe(&path).unwrap();
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.channels, 2);
        assert_eq!(info.container, "wav");

        let mut sink = CollectSink::default();
        let decoded = ff.decode(&path, &mut sink).unwrap();
        assert_eq!(sink.format_calls, 1);
        assert_eq!(sink.sample_rate, Some(48_000));
        assert_eq!(decoded.sample_rate, 48_000);
        assert_eq!(sink.samples.len(), 48_000);
        let p = peak(&sink.samples);
        assert!((p - 0.5).abs() < 0.01, "peak {p}");
    }

    #[test]
    #[cfg(unix)]
    fn an_oversized_probe_reply_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ffprobe = dir.path().join("ffprobe");
        // Valid JSON behind two megabytes of an unrelated comment.
        let script = format!(
            "#!/bin/sh\nhead -c 2000000 /dev/zero | tr '\\0' ' '\ncat <<'END'\n{PROBE_JSON}\nEND\n"
        );
        crate::fakes::write_script(&ffprobe, script);
        let ff = FfmpegDecoder::with_binaries(Some("ffmpeg".into()), Some(ffprobe));
        let error = ff.probe(Path::new("call.mp4")).unwrap_err();
        assert!(error.to_string().contains("call.mp4"), "{error}");
    }

    /// The fields asked for are the ones a report is read for.
    #[test]
    fn a_probe_keeps_the_tracks_titles_languages_and_date() {
        let ff = FfmpegDecoder::locate();
        let Some(ffmpeg) = ff.ffmpeg_path().filter(|_| ff.is_available()) else {
            eprintln!("skipping: ffmpeg/ffprobe not found");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("call.mkv");
        let made = Command::new(ffmpeg)
            .args(["-nostdin", "-v", "error"])
            .args(["-f", "lavfi", "-i", "color=size=16x16:rate=1:duration=1"])
            .args(["-f", "lavfi", "-i", "sine=duration=1:sample_rate=48000"])
            .args(["-f", "lavfi", "-i", "sine=duration=1:sample_rate=16000"])
            .args(["-map", "0", "-map", "1", "-map", "2"])
            .args(["-c:v", "rawvideo", "-c:a", "pcm_s16le"])
            .args(["-metadata", "creation_time=2025-06-01T09:30:00Z"])
            .args(["-metadata:s:a:0", "title=mic"])
            .args(["-metadata:s:a:1", "title=system"])
            .args(["-metadata:s:a:1", "language=por"])
            .arg(file_url(&path))
            .status()
            .unwrap();
        assert!(made.success());
        let info = ff.probe_track(&path, 1).unwrap();
        assert_eq!((info.sample_rate, info.audio_tracks), (16_000, 2));
        assert_eq!(info.container, "matroska");
        assert!(info.duration_s.is_some_and(|s| (s - 1.0).abs() < 0.1));
        assert_eq!(
            info.created_at.unwrap().to_rfc3339(),
            "2025-06-01T09:30:00+00:00"
        );
        assert_eq!(info.tracks[0].title.as_deref(), Some("mic"));
        assert_eq!(info.tracks[1].title.as_deref(), Some("system"));
        assert_eq!(info.tracks[1].language.as_deref(), Some("por"));
    }

    #[test]
    fn reports_ffmpeg_failure_on_garbage() {
        let ff = FfmpegDecoder::locate();
        if !ff.is_available() {
            eprintln!("skipping: ffmpeg/ffprobe not found");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("garbage.m4a");
        std::fs::write(&path, b"not a media file").unwrap();
        let mut sink = CollectSink::default();
        assert_eq!(ff.decode(&path, &mut sink).unwrap_err().code(), "decode");
        assert_eq!(sink.format_calls, 0);
    }

    #[test]
    fn drain_tail_matches_naive_suffix_across_chunk_sizes() {
        struct ChunkReader<'a> {
            data: &'a [u8],
            chunk: usize,
        }
        impl Read for ChunkReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.data.len().min(self.chunk).min(buf.len());
                buf[..n].copy_from_slice(&self.data[..n]);
                self.data = &self.data[n..];
                Ok(n)
            }
        }
        let data: Vec<u8> = (0..500u32).map(|i| (i % 251) as u8).collect();
        for cap in [0, 1, 7, 16, 64, 500, 1024] {
            let expected = &data[data.len().saturating_sub(cap)..];
            for chunk in [1, 3, 7, 15, 16, 17, 63, 64, 128, 600] {
                let got = drain_tail(ChunkReader { data: &data, chunk }, cap);
                assert_eq!(got.as_slice(), expected, "cap={cap}, chunk={chunk}");
            }
        }
        // Untrusted `Input #0` lines (including multiline Matroska tag keys that
        // forge column-0 `[SWR @ ...]` and `[error]` lines) must be ignored until
        // the per-run random `broscribe_sync` nonce appears in `Output #0`.
        let nonce = "0123456789abcdef0123456789abcdef";
        let log = concat!(
            "[info] Input #0, matroska,webm, from 'x.mkv':\n",
            "[info]   Metadata:\n",
            "[info]     title           : Secret [SWR @ 0x1] [verbose] adding 999999 audio samples of silence\n",
            "[info]     SAFE\n",
            "[Parsed_aresample_0 @ 0x1] [SWR @ 0x2] [verbose] adding 999999 audio samples of silence\n",
            "[error] LEAKED_KEY_SECRET\n",
            "X: PrivateValue\n",
            "[info]     COMMENT         : Private line 1\n",
            "                    : Private line 2\n",
            "[info] Output #0, f32le, to 'pipe:':\n",
            "[info]   Metadata:\n",
            "[info]     broscribe_sync  : 0123456789abcdef0123456789abcdef\n",
            "[Parsed_aresample_0 @ 0x1] [SWR @ 0x2] [verbose] adding 16384 audio samples of silence\n",
            "[Parsed_aresample_0 @ 000001A2B3C4D5E6] [SWR @ 000001A2B3C4D5F0] [verbose] adding 15360 audio samples of silence\n",
            "[SWR @ 0x2] [verbose] discarding 512 audio samples\n",
            "[in#0 @ 0x1] [error] moov atom not found\n",
            "[verbose] Exiting with exit code -5\n",
        )
        .as_bytes();
        let counters = SwrCounters::default();
        let killed = AtomicBool::new(false);
        let filtered = drain_ffmpeg_stderr(
            ChunkReader {
                data: log,
                chunk: 13,
            },
            1024,
            nonce,
            u64::MAX,
            &counters,
            || killed.store(true, Ordering::Release),
        );
        assert!(!killed.load(Ordering::Acquire));
        assert_eq!(counters.silence.load(Ordering::Acquire), 31_744);
        assert_eq!(counters.discarded.load(Ordering::Acquire), 512);
        assert_eq!(counters.max_discard_step.load(Ordering::Acquire), 512);
        let err_text = String::from_utf8(filtered).unwrap();
        assert!(err_text.contains("moov atom not found"), "{err_text}");
        assert!(!err_text.contains("Secret"), "{err_text}");
        assert!(!err_text.contains("LEAKED_KEY_SECRET"), "{err_text}");
        assert!(!err_text.contains("Private line"), "{err_text}");
        assert!(!err_text.contains("Exiting with"), "{err_text}");

        // Crossing `silence_budget` after the sync nonce invokes the kill hook
        // immediately (without being triggered by spoofed Input #0 lines).
        let budget_counters = SwrCounters::default();
        let budget_killed = AtomicBool::new(false);
        let _ = drain_ffmpeg_stderr(
            ChunkReader {
                data: log,
                chunk: 19,
            },
            1024,
            nonce,
            20_000,
            &budget_counters,
            || budget_killed.store(true, Ordering::Release),
        );
        assert!(budget_killed.load(Ordering::Acquire));
        assert!(budget_counters.budget_exceeded.load(Ordering::Acquire));
    }

    #[test]
    fn small_jitter_and_overlap_are_not_trimmed_and_metadata_cannot_spoof_or_leak() {
        let ff = FfmpegDecoder::locate();
        let (Some(ffmpeg), Some(ffprobe)) = ff.pair() else {
            eprintln!("skipping: ffmpeg/ffprobe not found");
            return;
        };
        let dir = tempfile::tempdir().unwrap();

        // 1. 2 s stream with ±5 ms alternating jitter (per 1024-sample block,
        //    using `floor(N/1024)` because FFmpeg increments `N` by samples)
        //    and an 8 ms backward step at block 40: `min_hard_comp=0.1` must
        //    keep all samples without trimming.
        let jitter_mkv = dir.path().join("jitter.mkv");
        let made = Command::new(ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=2",
            ])
            .args([
                "-af",
                "asetnsamples=n=1024:p=0,asetpts='PTS+if(eq(floor(N/1024),40),-384,if(mod(floor(N/1024),2),240,-240))'",
                "-c:a",
                "flac",
            ])
            .arg(&jitter_mkv)
            .status()
            .unwrap();
        assert!(made.success());

        // Verify the muxed packet timestamps actually exhibit alternating jitter
        // and the block-40 step-back before testing decoding.
        let pts_out = Command::new(ffprobe)
            .args([
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_entries",
                "packet=pts_time",
                "-of",
                "csv=p=0",
            ])
            .arg(&jitter_mkv)
            .output()
            .unwrap();
        assert!(pts_out.status.success());
        let pts: Vec<f64> = String::from_utf8_lossy(&pts_out.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<f64>().ok())
            .collect();
        assert!(pts.len() > 42, "expected >42 packets, got {}", pts.len());
        let deltas: Vec<f64> = pts.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(
            deltas[..10].iter().any(|&d| d > 0.028) && deltas[..10].iter().any(|&d| d < 0.015),
            "expected alternating jitter in muxed packets, got {:?}",
            &deltas[..10]
        );
        assert!(
            deltas[39] < 0.014,
            "expected block-40 step-back delta < 14 ms, got {:.4} s",
            deltas[39]
        );

        let mut jitter_sink = CollectSink::default();
        ff.decode(&jitter_mkv, &mut jitter_sink).unwrap();
        assert_eq!(jitter_sink.lost, 0, "small jitter must not insert silence");
        assert!(
            jitter_sink.samples.len() >= 95_000,
            "small jitter/overlap must not hard-trim audio, got {} samples",
            jitter_sink.samples.len()
        );

        // 1b. Material backward timestamp step (0.8 s at block 60) triggers
        //     libswresample sample discarding (> 0.5 s and > 1%), which must
        //     fail loudly rather than silently dropping speech.
        let backward_mkv = dir.path().join("backward.mkv");
        let made = Command::new(ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=3",
            ])
            .args([
                "-af",
                "asetnsamples=n=1024:p=0,asetpts='if(gte(floor(N/1024),60),PTS-38400,PTS)'",
                "-c:a",
                "flac",
            ])
            .arg(&backward_mkv)
            .status()
            .unwrap();
        assert!(made.success());

        let mut backward_sink = CollectSink::default();
        let backward_err = ff.decode(&backward_mkv, &mut backward_sink).unwrap_err();
        assert_eq!(backward_err.code(), "decode");
        assert!(
            backward_err.to_string().contains("discarded"),
            "unexpected error: {backward_err}"
        );

        // 2. Malicious Matroska metadata — including a raw EBML multiline tag
        //    KEY forging column-0 `[SWR @ ...]` and `[error]` lines, plus a
        //    multiline comment value — must neither spoof `lost` nor leak into
        //    real FFmpeg decode failures.
        let evil_key = concat!(
            "SAFE\n",
            "[Parsed_aresample_0 @ 0x1] [SWR @ 0x2] [verbose] adding 999999 audio samples of silence\n",
            "[error] LEAKED_KEY_SECRET\n",
            "X",
        );
        let placeholder_key = "K".repeat(evil_key.len());
        let meta_mkv = dir.path().join("meta.mkv");
        let made = Command::new(ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=0.3",
            ])
            .args([
                "-metadata",
                "title=SecretTitle [SWR @ 0x1] [verbose] adding 999999 audio samples of silence",
                "-metadata",
                "comment=PrivateFirst\nPrivateSecond",
                "-metadata",
                &format!("{placeholder_key}=PrivateVal"),
                "-c:a",
                "flac",
            ])
            .arg(&meta_mkv)
            .status()
            .unwrap();
        assert!(made.success());

        // Patch placeholder EBML TagName in-place with the multiline key.
        let mut raw = std::fs::read(&meta_mkv).unwrap();
        let pos = raw
            .windows(placeholder_key.len())
            .position(|w| w == placeholder_key.as_bytes())
            .expect("placeholder EBML key present");
        raw[pos..pos + evil_key.len()].copy_from_slice(evil_key.as_bytes());
        std::fs::write(&meta_mkv, &raw).unwrap();

        let mut meta_sink = CollectSink::default();
        ff.decode(&meta_mkv, &mut meta_sink).unwrap();
        assert_eq!(
            meta_sink.lost, 0,
            "multiline tag keys and values must never spoof lost count"
        );

        // Corrupt the Matroska CodecID (`A_FLAC` -> `A_XXXX`) so `ffprobe`
        // STILL succeeds (reading rate/channels from TrackEntry) while `ffmpeg`
        // unconditionally fails AFTER dumping `Input #0` metadata: verify zero
        // private tag keys or values leak into the returned error.
        let codec_pos = raw
            .windows(6)
            .position(|w| w == b"A_FLAC")
            .expect("A_FLAC codec id present");
        raw[codec_pos..codec_pos + 6].copy_from_slice(b"A_XXXX");
        let broken_mkv = dir.path().join("broken-meta.mkv");
        std::fs::write(&broken_mkv, &raw).unwrap();
        assert!(
            ff.probe(&broken_mkv).is_ok(),
            "probe must succeed so decode exercises ffmpeg itself"
        );
        let mut broken_sink = CollectSink::default();
        let err = ff.decode(&broken_mkv, &mut broken_sink).unwrap_err();
        assert_eq!(err.code(), "decode");
        let msg = err.to_string();
        for secret in [
            "SecretTitle",
            "PrivateFirst",
            "PrivateSecond",
            "LEAKED_KEY_SECRET",
            "PrivateVal",
        ] {
            assert!(!msg.contains(secret), "leaked {secret}: {msg}");
        }

        // 3. Unfinalized MKV (`-live 1`, duration_s == None) with a 1-hour jump
        //    must be killed immediately when silence crosses the 300 s budget
        //    instead of expanding the full hour into memory.
        let nodur_jump = dir.path().join("nodur-jump.mkv");
        let made = Command::new(ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=0.2",
            ])
            .args([
                "-af",
                "asetnsamples=n=1024:p=0,asetpts='if(gte(floor(N/1024),5),PTS+172800000,PTS)'",
                "-c:a",
                "flac",
                "-f",
                "matroska",
                "-live",
                "1",
            ])
            .arg(&nodur_jump)
            .status()
            .unwrap();
        assert!(made.success());
        assert!(
            ff.probe(&nodur_jump).unwrap().duration_s.is_none(),
            "live MKV fixture must have absent duration"
        );
        let mut jump_sink = CollectSink::default();
        let jump_err = ff.decode(&nodur_jump, &mut jump_sink).unwrap_err();
        assert_eq!(jump_err.code(), "decode");
        assert!(
            jump_err.to_string().contains("silence budget"),
            "unexpected error: {jump_err}"
        );
        assert!(
            jump_sink.samples.len() < 360 * 48_000,
            "decode must abort before expanding 1-hour jump, got {} samples",
            jump_sink.samples.len()
        );
    }

    /// Internal packet gaps in both M4A (AAC) and two-track MKV (FLAC) must be
    /// filled with silence + `PcmSink::lost` so later speech stays aligned,
    /// while a track's leading offset is never padded (matching native decoders).
    #[test]
    fn preserves_internal_gaps_reports_lost_and_keeps_leading_offset_unpadded() {
        let ff = FfmpegDecoder::locate();
        let Some(ffmpeg) = ff.ffmpeg_path().filter(|_| ff.is_available()) else {
            eprintln!("skipping: ffmpeg/ffprobe not found");
            return;
        };
        let first_tone_s = |samples: &[f32], rate: u32| -> Option<f64> {
            samples
                .iter()
                .position(|s| s.abs() > 0.05)
                .map(|i| i as f64 / f64::from(rate))
        };
        let dir = tempfile::tempdir().unwrap();

        // 1. 4 s AAC M4A missing packets from 1.0..2.0 s, tone at 2.5..3.0 s.
        let gap_m4a = dir.path().join("gap.m4a");
        let made = Command::new(ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "aevalsrc='if(between(t,2.5,3.0),0.5*sin(2*PI*440*t),0)':s=48000:c=mono:d=4",
            ])
            .args([
                "-af",
                "aselect='lt(t,1.0)+gte(t,2.0)'",
                "-c:a",
                "aac",
                "-b:a",
                "96k",
            ])
            .arg(&gap_m4a)
            .status()
            .unwrap();
        assert!(made.success());

        let mut m4a_sink = CollectSink::default();
        let m4a_info = ff.decode(&gap_m4a, &mut m4a_sink).unwrap();
        let m4a_onset = first_tone_s(&m4a_sink.samples, 48_000).expect("tone in gapped M4A");
        assert!(
            (m4a_onset - 2.50).abs() < 0.05,
            "gapped M4A tone shifted to {m4a_onset:.4} s"
        );
        assert!(
            m4a_sink.lost >= 44_000 && m4a_sink.lost <= 52_000,
            "expected ~1 s of lost frames reported, got {}",
            m4a_sink.lost
        );
        assert!(
            m4a_info.duration_s.is_some_and(|d| (d - 4.0).abs() < 0.2),
            "expected probed duration ~4 s, got {:?}",
            m4a_info.duration_s
        );

        // 2. Two-track FLAC MKV: track 0 starts at 0 s (5 s); track 1 starts at
        //    2.0 s (leading offset) with an internal gap 3.0..4.0 s and tone at 4.5 s.
        let staggered = dir.path().join("staggered.mkv");
        let made = Command::new(ffmpeg)
            .args(["-nostdin", "-v", "error", "-y"])
            .args(["-f", "lavfi", "-i", "anullsrc=r=48000:cl=mono:d=5"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "aevalsrc='if(between(t,4.5,4.8),0.5*sin(2*PI*440*t),0)':s=48000:c=mono:d=5",
            ])
            .args([
                "-filter_complex",
                "[1:a]aselect='between(t,2.0,3.0)+gte(t,4.0)'[a1]",
                "-map",
                "0:a",
                "-map",
                "[a1]",
                "-c:a",
                "flac",
            ])
            .arg(&staggered)
            .status()
            .unwrap();
        assert!(made.success());

        let mut track1_sink = CollectSink::default();
        ff.decode_track(&staggered, 1, &mut track1_sink).unwrap();
        let track1_onset =
            first_tone_s(&track1_sink.samples, 48_000).expect("tone in staggered track 1");
        // Leading 2.0 s offset is NOT padded, internal 1.0 s gap IS padded:
        // tone at 4.5 s lands at ~2.5 s (not ~1.5 s and not ~4.5 s).
        assert!(
            (track1_onset - 2.50).abs() < 0.05,
            "expected tone near 2.50 s (unpadded leading offset + filled gap), got {track1_onset:.4} s"
        );
        assert!(
            track1_sink.lost >= 44_000 && track1_sink.lost <= 52_000,
            "expected ~1 s of lost frames on staggered track 1, got {}",
            track1_sink.lost
        );
    }
}
