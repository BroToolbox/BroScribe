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
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;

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

    pub fn ffprobe_path(&self) -> Option<&Path> {
        self.pair().1.as_deref()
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

        let mut child = Command::new(ffmpeg)
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(file_url(path))
            .arg("-map")
            .arg(format!("0:a:{index}"))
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
        // Drained on its own thread so a chatty ffmpeg never blocks on a full pipe,
        // keeping only the bounded tail needed for error diagnostics.
        let stderr_reader = std::thread::spawn(move || drain_tail(stderr, STDERR_TAIL * 4));

        let hint_frames = info
            .duration_s
            .filter(|d| d.is_finite() && *d > 0.0)
            .map(|dur| (dur * f64::from(rate)).ceil().min(usize::MAX as f64) as usize);
        let mut formatted = false;
        let pumped = pump(
            &mut stdout,
            channels,
            rate,
            hint_frames,
            sink,
            &mut formatted,
        );
        if pumped.is_err() {
            let _ = child.kill();
        }
        drop(stdout);
        let status = child.wait();
        let stderr = stderr_reader.join().unwrap_or_default();
        let frames = pumped?;
        let status =
            status.map_err(|e| Error::io(format!("waiting for {}", ffmpeg.display()), e))?;
        if !status.success() {
            return Err(Error::Decode(format!(
                "{}: ffmpeg failed ({status}): {}",
                path.display(),
                tail(&stderr)
            )));
        }
        if !formatted {
            sink.format(rate)?;
        }
        info.duration_s = Some(frames as f64 / f64::from(rate));
        Ok(info)
    }
}

/// Reads interleaved f32le frames of `channels` channels from `reader` until
/// EOF, emitting them as mono (channel average) chunks. Calls `sink.format`
/// before the first samples and sets `formatted`. Returns the frame count.
fn pump(
    reader: &mut dyn Read,
    channels: u16,
    rate: u32,
    hint_frames: Option<usize>,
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
            sink.samples(&mono)?;
            frames += mono.len() as u64;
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
        let n = pump(&mut reader, 2, 48_000, Some(4), &mut sink, &mut formatted).unwrap();
        assert_eq!(n, 4);
        assert!(formatted);
        assert_eq!(sink.format_calls, 1);
        assert_eq!(sink.sample_rate, Some(48_000));
        assert_eq!(sink.samples, vec![0.5, 0.5, -0.5, 0.5]);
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
    }
}
