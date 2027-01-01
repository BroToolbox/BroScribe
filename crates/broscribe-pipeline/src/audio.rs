//! Audio input: decode through the [`DecoderChain`], convert to 16 kHz mono
//! f32 (design §6.3) and hash the source file.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read as _;
use std::ops::Range as Part;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub use broscribe_capture::resample::{Resample16k, TARGET_RATE};
use broscribe_core::{Error, Result, ops};
use broscribe_platform::ffmpeg_decoder::FfmpegDecoder;
use broscribe_platform::{DecoderChain, MediaInfo, PcmSink};
use sha2::{Digest, Sha256};

use crate::ranges::Range;

mod two_track;

/// One analysis track's address in stored or externally referenced audio.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackSource {
    pub track: String,
    pub path: std::path::PathBuf,
    pub track_index: usize,
    pub offset_s: f64,
    pub sha256: String,
    /// The file's saved size (0: only its hash was saved).
    pub bytes: u64,
}

/// Resolve logical tracks without mixing audio. Relative paths are relative to
/// the meeting directory; callers with a Library resolve that directory.
pub fn meeting_tracks(meeting: &broscribe_core::schema::Meeting) -> Vec<TrackSource> {
    let Some(recording) = meeting
        .recording
        .as_ref()
        .filter(|r| r.state == broscribe_core::schema::RecordingState::Available)
    else {
        return Vec::new();
    };
    if !recording.sources.is_empty() {
        return recording
            .sources
            .iter()
            .enumerate()
            .map(|(i, s)| TrackSource {
                track: meeting
                    .tracks
                    .get(i)
                    .map_or_else(|| format!("t{i}"), |t| t.id.clone()),
                path: s.path.clone(),
                track_index: s.track_index,
                offset_s: s.offset_s,
                sha256: s.sha256.clone(),
                bytes: 0,
            })
            .collect();
    }
    if meeting.tracks.is_empty() {
        return vec![TrackSource {
            track: "t0".into(),
            path: recording.path.clone(),
            track_index: 0,
            offset_s: 0.0,
            sha256: recording.sha256.clone(),
            bytes: recording.bytes,
        }];
    }
    meeting
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| TrackSource {
            track: t.id.clone(),
            path: recording.path.clone(),
            track_index: i,
            offset_s: 0.0,
            sha256: recording.sha256.clone(),
            bytes: recording.bytes,
        })
        .collect()
}

/// The files outside the library one operation has hashed, with the size and
/// modification time each had: a file is hashed again only when those change.
#[derive(Default)]
pub struct CheckedFiles(HashMap<PathBuf, (Stamp, String)>);

type Stamp = (u64, Option<SystemTime>);

impl CheckedFiles {
    /// [`file_sha256`], read once.
    pub fn hash(&mut self, path: &Path) -> Result<(String, u64)> {
        let meta = std::fs::metadata(path).map_err(|e| Error::io_at(path, e))?;
        let stamp = (meta.len(), meta.modified().ok());
        if let Some((seen, sha)) = self.0.get(path)
            && *seen == stamp
        {
            return Ok((sha.clone(), stamp.0));
        }
        let (sha, bytes) = file_sha256(path)?;
        self.0.insert(path.to_owned(), (stamp, sha.clone()));
        Ok((sha, bytes))
    }

    /// Refuses a file that no longer holds the audio saved as `sha256`,
    /// `bytes` long (0: not saved). Without a saved hash there is nothing to
    /// compare. Call it again after reading the file.
    pub fn check(&mut self, path: &Path, sha256: &str, bytes: u64) -> Result<()> {
        if sha256.is_empty() {
            return Ok(());
        }
        let meta = std::fs::metadata(path).map_err(|e| Error::io_at(path, e))?;
        if (bytes != 0 && bytes != meta.len()) || self.hash(path)?.0 != sha256 {
            return Err(ops::recording_changed(path));
        }
        Ok(())
    }

    /// [`Self::check`] of a referenced track; the library's own copies
    /// (relative paths) are not checked.
    pub(crate) fn check_track(&mut self, source: &TrackSource) -> Result<()> {
        if source.path.is_absolute() {
            self.check(&source.path, &source.sha256, source.bytes)?;
        }
        Ok(())
    }
}

/// Decodes one stored track. A referenced file must hold the audio it was
/// imported with.
pub fn decode_meeting_track(
    lib: &broscribe_core::Library,
    decoders: &DecoderChain,
    meeting: &broscribe_core::schema::Meeting,
    source: &TrackSource,
    checked: &mut CheckedFiles,
) -> Result<Vec<f32>> {
    read_track_with(lib, meeting, source, checked, false, |path, _| {
        Ok(decode_track_16k(decoders, path, source.track_index)?.samples)
    })
}

/// [`decode_meeting_track`], keeping only `ranges` of meeting time.
pub fn decode_meeting_ranges(
    lib: &broscribe_core::Library,
    decoders: &DecoderChain,
    meeting: &broscribe_core::schema::Meeting,
    source: &TrackSource,
    ranges: &[Range],
    checked: &mut CheckedFiles,
) -> Result<KeptSamples> {
    let parts = parts_of(ranges, source.offset_s);
    read_track_with(lib, meeting, source, checked, false, |path, _| {
        Ok(decode_parts(decoders, path, Some(source.track_index), &parts, usize::MAX)?.0)
    })
}

/// Reads one stored track, which must be the recording the meeting was made
/// from both before and after `read`. When `verify_owned` is true, library-owned
/// relative tracks are also verified through [`StoreRoot`] without following
/// symlinks (checking size, SHA-256 digest, and file version across `read`).
pub(crate) fn read_track_with<T>(
    lib: &broscribe_core::Library,
    meeting: &broscribe_core::schema::Meeting,
    source: &TrackSource,
    checked: &mut CheckedFiles,
    verify_owned: bool,
    read: impl FnOnce(&Path, &mut CheckedFiles) -> Result<T>,
) -> Result<T> {
    let path = crate::confirm::resolve_confirmation_track_path(lib, meeting, source)?;
    let owned_guard = if verify_owned && !source.path.is_absolute() {
        let root = broscribe_core::cleanup::StoreRoot::open(lib.root())?
            .ok_or_else(|| ops::recording_changed(&path))?;
        let version = root
            .verified_audio_version(&path, &source.sha256, source.bytes)?
            .ok_or_else(|| ops::recording_changed(&path))?;
        Some((root, version))
    } else {
        None
    };
    checked.check_track(source)?;
    let samples = read(&path, checked)?;
    checked.check_track(source)?;
    if let Some((root, version)) = owned_guard
        && root.file_version(&path) != Some(version)
    {
        return Err(ops::recording_changed(&path));
    }
    Ok(samples)
}

/// Playback alone mixes tracks. Analysis and voice identity never do.
pub fn playback_mix(
    lib: &broscribe_core::Library,
    decoders: &DecoderChain,
    meeting: &broscribe_core::schema::Meeting,
) -> Result<Vec<f32>> {
    playback_mix_with(lib, decoders, meeting, false, &|| false)
}

fn playback_mix_with(
    lib: &broscribe_core::Library,
    decoders: &DecoderChain,
    meeting: &broscribe_core::schema::Meeting,
    verify_owned: bool,
    stop: &dyn Fn() -> bool,
) -> Result<Vec<f32>> {
    let mut mix = Vec::new();
    let mut checked = CheckedFiles::default();
    for source in meeting_tracks(meeting) {
        if stop() {
            return Err(clip_cancelled());
        }
        let offset = crate::multitrack::offset_frames(source.offset_s)?;
        let samples = read_track_with(
            lib,
            meeting,
            &source,
            &mut checked,
            verify_owned,
            |path, _| {
                Ok(
                    decode_whole_with(decoders, path, Some(source.track_index), stop)?
                        .0
                        .samples,
                )
            },
        )?;
        let skip = offset.saturating_neg().max(0) as usize;
        let start = offset.max(0) as usize;
        if mix.is_empty() && skip == 0 && start == 0 {
            // Avoid a second full-track allocation (~230 MiB/h) for the common
            // track-0 / single-track zero-offset case.
            mix = samples;
            continue;
        }
        let samples = &samples[skip.min(samples.len())..];
        mix.resize(mix.len().max(start + samples.len()), 0.0);
        for (out, input) in mix[start..].iter_mut().zip(samples) {
            *out += input;
        }
    }
    let peak = mix.iter().fold(1.0f32, |a, b| a.max(b.abs()));
    if peak > 1.0 {
        for sample in &mut mix {
            *sample /= peak;
        }
    }
    Ok(mix)
}

/// Samples `clip` of [`playback_mix`], `None` outside the recording. A single
/// track or a pair with independent decoders keeps only the clip and the
/// peak over the entire recording. Other mixes use the whole playback buffer.
pub fn playback_clip(
    lib: &broscribe_core::Library,
    decoders: &DecoderChain,
    meeting: &broscribe_core::schema::Meeting,
    clip: Part<usize>,
) -> Result<Option<Vec<f32>>> {
    playback_clip_checked(lib, decoders, meeting, clip, false, false, &|| false)
}

/// Like [`playback_clip`], with optional owned-recording verification (no-follow
/// SHA-256 + version checks for relative library tracks), trailing-end clamping
/// (for ASR token padding on line clips), and cooperative cancellation via `stop`.
pub fn playback_clip_checked(
    lib: &broscribe_core::Library,
    decoders: &DecoderChain,
    meeting: &broscribe_core::schema::Meeting,
    clip: Part<usize>,
    verify_owned: bool,
    clamp_end: bool,
    stop: &dyn Fn() -> bool,
) -> Result<Option<Vec<f32>>> {
    if stop() {
        return Err(clip_cancelled());
    }
    if clip.start > clip.end || (clamp_end && clip.start == clip.end) {
        return Ok(None);
    }
    let tracks = meeting_tracks(meeting);
    let [source] = tracks.as_slice() else {
        if let [a, b] = tracks.as_slice()
            && decoders.0.iter().all(|d| d.independent_track_reads())
        {
            // Keep both before/after checks around every pass, including a
            // duration retry. Share the file hash for a common container.
            let mut checked = CheckedFiles::default();
            let first = crate::multitrack::offset_frames(a.offset_s)?;
            return read_track_with(
                lib,
                meeting,
                a,
                &mut checked,
                verify_owned,
                |pa, checked| {
                    if stop() {
                        return Err(clip_cancelled());
                    }
                    let second = crate::multitrack::offset_frames(b.offset_s)?;
                    read_track_with(lib, meeting, b, checked, verify_owned, |pb, _| {
                        two_track::clip(
                            decoders,
                            [(pa, a.track_index, first), (pb, b.track_index, second)],
                            clip,
                            clamp_end,
                            stop,
                        )
                    })
                },
            );
        }
        let mix = playback_mix_with(lib, decoders, meeting, verify_owned, stop)?;
        return Ok(clip_end(&clip, mix.len(), clamp_end).map(|end| mix[clip.start..end].to_vec()));
    };
    let offset = crate::multitrack::offset_frames(source.offset_s)?;
    let (skip, start) = crate::multitrack::placement(offset, usize::MAX);
    let local = |frame: usize| frame.saturating_sub(start).saturating_add(skip);
    let part = local(clip.start)..local(clip.end);
    let mut checked = CheckedFiles::default();
    let (mut kept, peak) = read_track_with(
        lib,
        meeting,
        source,
        &mut checked,
        verify_owned,
        |path, _| {
            let parts = std::slice::from_ref(&part);
            decode_parts_with(decoders, path, Some(source.track_index), parts, skip, stop)
        },
    )?;
    let available_end = start + kept.total().saturating_sub(skip);
    let Some(effective_end) = clip_end(&clip, available_end, clamp_end) else {
        return Ok(None);
    };
    let mut samples = kept.parts.remove(0).1;
    // Silence before a track that starts later.
    let lead_silence = start
        .saturating_sub(clip.start)
        .min(effective_end.saturating_sub(clip.start));
    samples.splice(..0, std::iter::repeat_n(0.0, lead_silence));
    if peak > 1.0 {
        for sample in &mut samples {
            *sample /= peak;
        }
    }
    Ok(Some(samples))
}

fn clip_end(clip: &Part<usize>, available: usize, clamp: bool) -> Option<usize> {
    if clamp {
        (clip.start < available).then_some(clip.end.min(available))
    } else {
        (clip.end <= available).then_some(clip.end)
    }
}

fn clip_cancelled() -> Error {
    Error::Service {
        code: "cancelled",
        message: "The clip was canceled.".into(),
    }
}

/// 16 kHz mono samples addressed by their place in the whole track.
pub trait Samples {
    /// Samples in the whole track.
    fn total(&self) -> usize;
    fn part(&self, part: Part<usize>) -> Result<&[f32]>;
}

impl<T: AsRef<[f32]> + ?Sized> Samples for T {
    fn total(&self) -> usize {
        self.as_ref().len()
    }

    fn part(&self, part: Part<usize>) -> Result<&[f32]> {
        Ok(&self.as_ref()[part])
    }
}

/// The wanted parts of a decoded track. Reading any other part is an error,
/// never silence.
pub struct KeptSamples {
    total: usize,
    /// In track order, each with its samples.
    parts: Vec<(Part<usize>, Vec<f32>)>,
}

impl KeptSamples {
    /// A whole decoded track.
    pub(crate) fn whole(samples: Vec<f32>) -> Self {
        Self {
            total: samples.len(),
            parts: vec![(0..usize::MAX, samples)],
        }
    }

    fn find(&self, wanted: &Part<usize>) -> Option<&(Part<usize>, Vec<f32>)> {
        self.parts
            .iter()
            .find(|(part, _)| part.start <= wanted.start && wanted.end <= part.end)
    }

    /// Whether `ranges` of meeting time were kept, on a track that starts at
    /// `offset_s`.
    pub(crate) fn holds(&self, ranges: &[Range], offset_s: f64) -> bool {
        parts_of(ranges, offset_s)
            .iter()
            .all(|part| self.find(part).is_some())
    }
}

impl Samples for KeptSamples {
    fn total(&self) -> usize {
        self.total
    }

    fn part(&self, part: Part<usize>) -> Result<&[f32]> {
        if part.is_empty() {
            return Ok(&[]);
        }
        self.find(&part)
            .and_then(|(kept, samples)| samples.get(part.start - kept.start..part.end - kept.start))
            .ok_or_else(|| Error::Internal("audio outside the decoded ranges".into()))
    }
}

/// The samples `ranges` of meeting time can touch on a track that starts at
/// `offset_s`: [`slice_s`] rounds a boundary, `analyze::embed_ranges` cuts it.
fn parts_of(ranges: &[Range], offset_s: f64) -> Vec<Part<usize>> {
    let rate = f64::from(TARGET_RATE);
    crate::ranges::union(ranges.iter().map(|(a, b)| (a - offset_s, b - offset_s)))
        .into_iter()
        .map(|(a, b)| (a * rate) as usize..(b * rate).ceil() as usize)
        .filter(|part| !part.is_empty())
        .collect()
}

/// Resamples the whole stream, like [`Resample16k`], and keeps parts of it.
struct RangeSink {
    resample: Resample16k,
    kept: KeptSamples,
    lost: bool,
    /// Largest magnitude from this sample of the track on.
    peak_from: usize,
    peak: f32,
}

impl RangeSink {
    fn new(parts: &[Part<usize>], peak_from: usize) -> Self {
        Self {
            resample: Resample16k::new(),
            lost: false,
            kept: KeptSamples {
                total: 0,
                parts: parts.iter().map(|p| (p.clone(), Vec::new())).collect(),
            },
            peak_from,
            peak: 0.0,
        }
    }

    fn keep(&mut self) {
        let samples = self.resample.output();
        let KeptSamples { total, parts } = &mut self.kept;
        let (from, to) = (*total, *total + samples.len());
        *total = to;
        let first = parts.partition_point(|(part, _)| part.end <= from);
        for (part, kept) in parts[first..].iter_mut().take_while(|(p, _)| p.start < to) {
            kept.extend_from_slice(&samples[part.start.max(from) - from..part.end.min(to) - from]);
        }
        let heard = samples.iter().skip(self.peak_from.saturating_sub(from));
        self.peak = heard.fold(self.peak, |a, b| a.max(b.abs()));
        self.resample.discard_output();
    }

    fn finish(mut self) -> (KeptSamples, f32) {
        self.resample.flush();
        self.keep();
        (self.kept, self.peak)
    }
}

impl PcmSink for RangeSink {
    fn lost(&mut self, frames: u64) {
        self.lost |= frames != 0;
    }

    fn format(&mut self, sample_rate: u32) -> Result<()> {
        self.resample.format(sample_rate)
    }

    fn samples(&mut self, mono: &[f32]) -> Result<()> {
        self.resample.samples(mono)?;
        self.keep();
        Ok(())
    }
}

/// Keep only a single track-local window. A decoder can replace lost
/// packets with silence for playback, but that is not recognition evidence.
pub(crate) fn decode_passage(
    chain: &DecoderChain,
    path: &Path,
    index: usize,
    part: Part<usize>,
) -> Result<Vec<f32>> {
    let (sink, ..) = decode_checked(
        chain,
        path,
        Some(index),
        || RangeSink::new(std::slice::from_ref(&part), usize::MAX),
        |s| s.resample.emitted_s(),
    )?;
    if sink.lost {
        return Err(Error::InvalidInput("incomplete audio track".into()));
    }
    Ok(sink.finish().0.parts.remove(0).1)
}

/// Emitted duration and container duration may differ by this share before
/// the file is decoded again with ffmpeg (some AAC streams decode at the
/// wrong rate).
const DURATION_TOLERANCE: f64 = 0.02;

/// Bytes read per hashing step.
const HASH_CHUNK: usize = 1 << 20;

/// A decoded recording at [`TARGET_RATE`].
#[derive(Clone, Debug)]
pub struct DecodedAudio {
    /// 16 kHz mono f32.
    pub samples: Vec<f32>,
    /// What the decoder reported (its `sample_rate` is the decoded rate,
    /// before conversion).
    pub info: MediaInfo,
    /// Whether the duration check sent the file through ffmpeg again.
    pub redecoded_with_ffmpeg: bool,
}

impl DecodedAudio {
    pub fn duration_s(&self) -> f64 {
        self.samples.len() as f64 / f64::from(TARGET_RATE)
    }
}

/// Decodes `path` to 16 kHz mono f32.
///
/// After decoding, the emitted duration (samples ÷ decoded rate) is compared
/// with the container's duration; when they differ by more than 2 %, the
/// result is thrown away and the file is decoded again with the chain's ffmpeg
/// decoder, explicitly (the chain itself never falls back after emitting).
/// Without ffmpeg the first result is kept and a warning is logged.
pub fn decode_16k(chain: &DecoderChain, path: &Path) -> Result<DecodedAudio> {
    decode_whole(chain, path, None)
}

/// [`decode_16k`] for the `index`-th audio track (container order), with the
/// same duration check and ffmpeg fallback.
pub fn decode_track_16k(chain: &DecoderChain, path: &Path, index: usize) -> Result<DecodedAudio> {
    decode_whole(chain, path, Some(index))
}

/// [`decode_16k`], keeping only `ranges` in seconds. The whole file is still
/// decoded, so the kept samples are exactly those of a full decode.
pub fn decode_ranges_16k(
    chain: &DecoderChain,
    path: &Path,
    ranges: &[Range],
) -> Result<KeptSamples> {
    Ok(decode_parts(chain, path, None, &parts_of(ranges, 0.0), usize::MAX)?.0)
}

struct CancelSink<'a, S> {
    inner: S,
    stop: &'a dyn Fn() -> bool,
}

impl<S: PcmSink> PcmSink for CancelSink<'_, S> {
    fn format(&mut self, sample_rate: u32) -> Result<()> {
        if (self.stop)() {
            return Err(clip_cancelled());
        }
        self.inner.format(sample_rate)
    }

    fn reserve_hint(&mut self, frames: usize) {
        self.inner.reserve_hint(frames);
    }

    fn lost(&mut self, frames: u64) {
        self.inner.lost(frames);
    }

    fn samples(&mut self, mono: &[f32]) -> Result<()> {
        if (self.stop)() {
            return Err(clip_cancelled());
        }
        self.inner.samples(mono)
    }
}

/// `parts` of a track, and its largest magnitude from sample `peak_from` on.
fn decode_parts(
    chain: &DecoderChain,
    path: &Path,
    index: Option<usize>,
    parts: &[Part<usize>],
    peak_from: usize,
) -> Result<(KeptSamples, f32)> {
    decode_parts_with(chain, path, index, parts, peak_from, &|| false)
}

fn decode_parts_with(
    chain: &DecoderChain,
    path: &Path,
    index: Option<usize>,
    parts: &[Part<usize>],
    peak_from: usize,
    stop: &dyn Fn() -> bool,
) -> Result<(KeptSamples, f32)> {
    let new = || CancelSink {
        inner: RangeSink::new(parts, peak_from),
        stop,
    };
    if parts.is_empty() {
        return Ok(new().inner.finish());
    }
    let (sink, ..) = decode_checked(chain, path, index, new, |s| s.inner.resample.emitted_s())?;
    Ok(sink.inner.finish())
}

fn decode_whole(chain: &DecoderChain, path: &Path, index: Option<usize>) -> Result<DecodedAudio> {
    decode_whole_with(chain, path, index, &|| false).map(|(audio, _)| audio)
}

/// Retain the successful decoder's name for benchmark process accounting.
pub(crate) fn decode_whole_with<'a>(
    chain: &'a DecoderChain,
    path: &Path,
    index: Option<usize>,
    stop: &dyn Fn() -> bool,
) -> Result<(DecodedAudio, &'a str)> {
    let new = || CancelSink {
        inner: Resample16k::new(),
        stop,
    };
    let (sink, info, redecoded_with_ffmpeg, decoder) =
        decode_checked(chain, path, index, new, |s| s.inner.emitted_s())?;
    Ok((
        DecodedAudio {
            samples: sink.inner.finish(),
            info,
            redecoded_with_ffmpeg,
        },
        decoder,
    ))
}

/// Fills a sink from `new`, with the duration check of [`decode_16k`]; `true`
/// when ffmpeg decoded the file again.
fn decode_checked<'a, S: PcmSink>(
    chain: &'a DecoderChain,
    path: &Path,
    index: Option<usize>,
    new: impl Fn() -> S,
    emitted_s: impl Fn(&S) -> Option<f64>,
) -> Result<(S, MediaInfo, bool, &'a str)> {
    let mut sink = new();
    let (info, retry, decoder) = first_decode(chain, path, index, &mut sink, emitted_s)?;
    if let Some(ffmpeg) = retry {
        drop(sink);
        let mut sink = new();
        let info = match index {
            None => ffmpeg.decode(path, &mut sink)?,
            Some(i) => ffmpeg.decode_track(path, i, &mut sink)?,
        };
        return Ok((sink, info, true, ffmpeg.name()));
    }
    Ok((sink, info, false, decoder))
}

/// Choose a duration retry before committing any output. A streaming mix
/// must discard both tracks' provisional samples if either needs a retry.
pub(crate) fn first_decode<'a, S: PcmSink>(
    chain: &'a DecoderChain,
    path: &Path,
    index: Option<usize>,
    sink: &mut S,
    emitted_s: impl Fn(&S) -> Option<f64>,
) -> Result<(
    MediaInfo,
    Option<&'a dyn broscribe_platform::MediaDecoder>,
    &'a str,
)> {
    let (info, used_decoder) = match index {
        None => chain.decode_with_name(path, sink)?,
        Some(i) => chain.decode_track_with_name(path, i, sink)?,
    };
    if used_decoder != FfmpegDecoder::NAME && duration_mismatch(emitted_s(sink), info.duration_s) {
        match chain
            .0
            .iter()
            .find(|d| d.name() == FfmpegDecoder::NAME && d.is_available())
        {
            Some(ffmpeg) => {
                tracing::warn!(
                    container = %info.container,
                    track = index,
                    emitted_s = emitted_s(sink),
                    container_s = info.duration_s,
                    "decoded duration differs from the container's; decoding again with ffmpeg"
                );
                return Ok((info, Some(ffmpeg.as_ref()), used_decoder));
            }
            None => tracing::warn!(
                container = %info.container,
                track = index,
                emitted_s = emitted_s(sink),
                container_s = info.duration_s,
                "decoded duration differs from the container's and ffmpeg is not installed"
            ),
        }
    }
    Ok((info, None, used_decoder))
}

fn duration_mismatch(emitted: Option<f64>, container: Option<f64>) -> bool {
    match (emitted, container) {
        (Some(e), Some(c)) if c > 0.0 && c.is_finite() => (e - c).abs() / c > DURATION_TOLERANCE,
        _ => false,
    }
}

/// Lowercase hex SHA-256 of the file's content (streamed) and its size.
pub fn file_sha256(path: &Path) -> Result<(String, u64)> {
    let mut f = File::open(path).map_err(|e| Error::io_at(path, e))?;
    hash_audio(&mut f, path)
}

pub(crate) fn hash_audio(f: &mut File, path: &Path) -> Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_CHUNK];
    let mut bytes = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(|e| Error::io_at(path, e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        bytes += n as u64;
    }
    Ok((broscribe_core::schema::hex(&hasher.finalize()), bytes))
}

/// `samples[start..end]` for a range in seconds, clamped to the buffer.
pub fn slice_s(samples: &[f32], start_s: f64, end_s: f64) -> &[f32] {
    &samples[part_s(samples.len(), start_s, end_s)]
}

/// The samples of a range in seconds, clamped to a track of `total` samples.
pub fn part_s(total: usize, start_s: f64, end_s: f64) -> Part<usize> {
    let rate = f64::from(TARGET_RATE);
    let a = ((start_s.max(0.0) * rate).round() as usize).min(total);
    let b = ((end_s.max(0.0) * rate).round() as usize).clamp(a, total);
    a..b
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::write_wav;
    use broscribe_platform::MediaDecoder;
    use broscribe_platform::fakes::FakeDecoder;
    use broscribe_platform::symphonia_decoder::SymphoniaDecoder;

    /// Emits one second for any track but reports a container duration twice
    /// as long (a stream decoded at the wrong rate).
    struct LyingDecoder;

    impl MediaDecoder for LyingDecoder {
        fn name(&self) -> &str {
            "lying"
        }
        fn probe(&self, _: &Path) -> Result<MediaInfo> {
            unreachable!()
        }
        fn decode(&self, path: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
            self.decode_track(path, 0, sink)
        }
        fn decode_track(&self, _: &Path, _: usize, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
            sink.format(16_000)?;
            sink.samples(&[0.1; 16_000])?;
            Ok(MediaInfo {
                sample_rate: 16_000,
                channels: 1,
                duration_s: Some(2.0),
                created_at: None,
                audio_tracks: 2,
                container: "mp4".into(),
                ..Default::default()
            })
        }
    }

    /// A stand-in for ffmpeg that reads every track at the right length;
    /// track `i` carries the value `0.1 * (i + 1)`.
    struct TrackFfmpeg;

    impl MediaDecoder for TrackFfmpeg {
        fn name(&self) -> &str {
            FfmpegDecoder::NAME
        }
        fn probe(&self, _: &Path) -> Result<MediaInfo> {
            unreachable!()
        }
        fn decode(&self, path: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
            self.decode_track(path, 0, sink)
        }
        fn decode_track(
            &self,
            _: &Path,
            index: usize,
            sink: &mut dyn PcmSink,
        ) -> Result<MediaInfo> {
            sink.format(16_000)?;
            sink.samples(&vec![0.1 * (index + 1) as f32; 32_000])?;
            Ok(MediaInfo {
                sample_rate: 16_000,
                channels: 1,
                duration_s: Some(2.0),
                audio_tracks: 2,
                container: "mp4".into(),
                ..Default::default()
            })
        }
    }

    /// Track-addressed decoding (confirm, re-embed, reprocess, multi-track
    /// imports) runs the same duration check and redecodes that track.
    #[test]
    fn track_duration_mismatch_redecodes_the_same_track_with_ffmpeg() {
        let chain = DecoderChain::new(vec![Box::new(LyingDecoder), Box::new(TrackFfmpeg)]);
        let d = decode_track_16k(&chain, Path::new("/tmp/x.m4a"), 1).unwrap();
        assert!(d.redecoded_with_ffmpeg);
        assert_eq!(d.samples.len(), 32_000);
        assert!((d.samples[0] - 0.2).abs() < 1e-6);
        let part = 8_000..24_000;
        let parts = std::slice::from_ref(&part);
        let (kept, _) = decode_parts(&chain, Path::new("/tmp/x.m4a"), Some(1), parts, 0).unwrap();
        assert_eq!(kept.total(), 32_000);
        assert_eq!(kept.part(part.clone()).unwrap(), &d.samples[part]);

        let source = crate::manifest::ManifestSource {
            path: "/tmp/x.m4a".into(),
            audio_track_index: Some(1),
            role: broscribe_core::schema::TrackRole::Mixed,
            person_hint: None,
            offset_s: 0.0,
        };
        let samples = crate::multitrack::decode_source(&chain, &source).unwrap();
        assert_eq!(samples.len(), 32_000);
        assert!((samples[0] - 0.2).abs() < 1e-6);
    }

    #[test]
    fn wav_at_16k_passes_through_and_8k_is_resampled() {
        let dir = tempfile::tempdir().unwrap();
        let chain = DecoderChain::new(vec![Box::new(SymphoniaDecoder::new())]);

        let p16 = dir.path().join("a16.wav");
        write_wav(&p16, 16_000, &vec![0.25; 16_000]);
        let d = decode_16k(&chain, &p16).unwrap();
        assert_eq!(d.samples.len(), 16_000);
        assert!(!d.redecoded_with_ffmpeg);

        let p8 = dir.path().join("a8.wav");
        let tone: Vec<f32> = (0..8_000)
            .map(|i| 0.5 * (std::f32::consts::TAU * 200.0 * i as f32 / 8_000.0).sin())
            .collect();
        write_wav(&p8, 8_000, &tone);
        let d = decode_16k(&chain, &p8).unwrap();
        let n = d.samples.len() as f64;
        assert!((n - 16_000.0).abs() < 160.0, "{n}");
    }

    #[test]
    fn duration_mismatch_redecodes_with_ffmpeg() {
        let chain = DecoderChain::new(vec![
            Box::new(LyingDecoder),
            Box::new(FakeDecoder::new(
                FfmpegDecoder::NAME,
                16_000,
                vec![0.2; 32_000],
            )),
        ]);
        let d = decode_16k(&chain, Path::new("/tmp/x.m4a")).unwrap();
        assert!(d.redecoded_with_ffmpeg);
        assert_eq!(d.samples.len(), 32_000);

        // Without ffmpeg the first result stays.
        let chain = DecoderChain::new(vec![Box::new(LyingDecoder)]);
        let d = decode_16k(&chain, Path::new("/tmp/x.m4a")).unwrap();
        assert_eq!(d.samples.len(), 16_000);

        // When ffmpeg already produced the first result (e.g. a track with a
        // leading offset shorter than the container duration), do not re-run it.
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        struct CountingFfmpeg(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl MediaDecoder for CountingFfmpeg {
            fn name(&self) -> &str {
                FfmpegDecoder::NAME
            }
            fn probe(&self, _: &Path) -> Result<MediaInfo> {
                unreachable!()
            }
            fn decode(&self, path: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
                self.decode_track(path, 0, sink)
            }
            fn decode_track(
                &self,
                _: &Path,
                _: usize,
                sink: &mut dyn PcmSink,
            ) -> Result<MediaInfo> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                sink.format(16_000)?;
                sink.samples(&[0.1; 16_000])?;
                Ok(MediaInfo {
                    sample_rate: 16_000,
                    channels: 1,
                    duration_s: Some(2.0),
                    container: "matroska".into(),
                    ..Default::default()
                })
            }
        }
        let chain = DecoderChain::new(vec![Box::new(CountingFfmpeg(calls.clone()))]);
        let d = decode_16k(&chain, Path::new("/tmp/x.mkv")).unwrap();
        assert!(!d.redecoded_with_ffmpeg);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn sha256_of_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.bin");
        std::fs::write(&p, b"abc").unwrap();
        let (sha, bytes) = file_sha256(&p).unwrap();
        assert_eq!(bytes, 3);
        assert_eq!(
            sha,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// A lost filter tail or a boundary one sample off changes the noise.
    #[test]
    fn kept_ranges_equal_a_full_decode_sample_for_sample() {
        let mut seed = 1u32;
        let noise: Vec<f32> = (0..150_000)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 16) as f32 / 40_000.0 - 0.8
            })
            .collect();
        // Out of order, overlapping, between samples and past the end.
        let ranges = [(1.0, 1.7), (0.00004, 0.3), (0.25, 0.50004), (2.9, 99.0)];
        for rates in [
            &[16_000][..],
            &[44_100],
            &[48_000],
            &[48_000, 44_100, 16_000],
        ] {
            let mut full = Resample16k::new();
            let mut kept = RangeSink::new(&parts_of(&ranges, 0.0), 30_000);
            for sink in [&mut full as &mut dyn PcmSink, &mut kept] {
                for &rate in rates {
                    sink.format(rate).unwrap();
                    for chunk in noise.chunks(1_021) {
                        sink.samples(chunk).unwrap();
                    }
                }
            }
            let (full, (kept, peak)) = (full.finish(), kept.finish());
            assert_eq!(kept.total(), full.len());
            assert_eq!(peak, full[30_000..].iter().fold(0.0, |a, b| b.abs().max(a)));
            for (a, b) in ranges {
                let cut = |s: f64| ((s * 16_000.0) as usize).min(full.len());
                for part in [part_s(full.len(), a, b), cut(a)..cut(b)] {
                    assert_eq!(kept.part(part.clone()).unwrap(), &full[part], "{rates:?}");
                }
            }
            assert!(kept.part(32_000..32_001).is_err(), "not asked for");
        }
        // Before the track starts there is nothing to decode.
        assert!(parts_of(&[(2.0, 5.0)], 10.0).is_empty());
    }

    #[test]
    fn slices_clamp() {
        let s = vec![0.0; 16_000];
        assert_eq!(slice_s(&s, 0.5, 2.0).len(), 8_000);
        assert_eq!(slice_s(&s, 2.0, 3.0).len(), 0);
    }

    #[test]
    fn a_file_is_hashed_once_and_compared_with_what_was_saved() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("call.wav");
        std::fs::write(&path, "first").unwrap();
        let sha = file_sha256(&path).unwrap().0;
        let time = std::fs::metadata(&path).unwrap().modified().unwrap();
        let write = |text: &str, seconds| {
            std::fs::write(&path, text).unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            let later = time + std::time::Duration::from_secs(seconds);
            file.set_modified(later).unwrap();
        };
        let mut checked = CheckedFiles::default();
        let mut refused = |sha: &str, bytes| match checked.check(&path, sha, bytes) {
            Ok(()) => false,
            Err(e) => {
                assert!(ops::is_recording_changed(&e), "{e}");
                true
            }
        };
        assert!(!refused("", 9), "no hash was saved");
        assert!(refused(&sha, 9), "another size");
        assert!(!refused(&sha, 5));
        write("other", 0);
        assert!(!refused(&sha, 5), "same size and time: not hashed again");
        write("other", 1);
        assert!(refused(&sha, 5), "another time: hashed again");
        write("first", 2);
        assert!(!refused(&sha, 5), "the same bytes saved again");
    }

    #[test]
    fn playback_mix_rejects_unbounded_offsets_and_preserves_zero_offset_move_path() {
        use broscribe_core::schema::{
            Handling, Meeting, Recording, RecordingSource, RecordingState, Source, now,
        };

        let tmp = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(tmp.path()).unwrap();
        let mut m = Meeting::new(
            broscribe_core::MeetingId::parse("m-000001").unwrap(),
            Source::Import,
            now(),
        );
        let track_path = tmp.path().join("t0.wav");
        write_wav(&track_path, 16_000, &[0.5, -0.5, 1.5, -1.5]);
        let chain = DecoderChain::new(vec![Box::new(SymphoniaDecoder::new())]);

        // Unbounded or non-finite offset must fail fast with invalid_input before decoding.
        for bad_offset in [f64::NAN, f64::INFINITY, 1_000_000.0] {
            m.recording = Some(Recording {
                state: RecordingState::Available,
                handling: Handling::Reference,
                path: track_path.clone(),
                original_path: None,
                sha256: "0".repeat(64),
                bytes: 0,
                source_sha256: None,
                sources: vec![RecordingSource {
                    path: track_path.clone(),
                    track_index: 0,
                    offset_s: bad_offset,
                    sha256: file_sha256(&track_path).unwrap().0,
                }],
                retention_override: None,
                delete_after: None,
            });
            let err = playback_mix(&lib, &chain, &m).unwrap_err();
            assert_eq!(err.code(), "invalid_input", "offset {bad_offset}");
        }

        // Valid zero-offset track moves directly into `mix` and still normalizes peak > 1.0.
        m.recording.as_mut().unwrap().sources[0].offset_s = 0.0;
        let mixed = playback_mix(&lib, &chain, &m).unwrap();
        assert_eq!(mixed.len(), 4);
        assert!((mixed[2] - 1.0).abs() < 1e-4, "{mixed:?}");
        assert!((mixed[3] + 1.0).abs() < 1e-4, "{mixed:?}");

        // A clip of one track is its stretch of the mix at both ends, wherever
        // the track starts. Its loud start counts only while it is heard.
        let mut loud: Vec<f32> = (0..48_000).map(|i| (i % 97) as f32 / 100.0).collect();
        loud[..4_800].fill(-2.0);
        let decoder = |samples| Box::new(FakeDecoder::new("loud", 48_000, samples));
        let chain = DecoderChain::new(vec![decoder(loud)]);
        let reversed = Part { start: 4, end: 2 };
        assert_eq!(playback_clip(&lib, &chain, &m, reversed).unwrap(), None);
        for offset_s in [0.0, 0.250_04, -0.05, -0.250_04, -2.0] {
            m.recording.as_mut().unwrap().sources[0].offset_s = offset_s;
            let mix = playback_mix(&lib, &chain, &m).unwrap();
            let end = mix.len();
            let part = |a: usize, b: usize| a.min(end)..b.min(end);
            for clip in [
                part(0, 9),
                part(3_990, 4_090),
                part(end.saturating_sub(9), end),
            ] {
                let samples = playback_clip(&lib, &chain, &m, clip.clone()).unwrap();
                assert_eq!(
                    samples.as_deref(),
                    mix.get(clip.clone()),
                    "{offset_s} {clip:?}"
                );
            }
            let past = playback_clip(&lib, &chain, &m, end..end + 1).unwrap();
            assert_eq!(past, None, "{offset_s}");
        }
    }

    #[test]
    fn cancel_sink_forwards_reserve_hint_and_lost_while_preserving_stop_checks() {
        #[derive(Default)]
        struct ProbeSink {
            rate: Option<u32>,
            hints: Vec<usize>,
            lost: Vec<u64>,
            samples: Vec<f32>,
        }
        impl PcmSink for ProbeSink {
            fn format(&mut self, sample_rate: u32) -> Result<()> {
                self.rate = Some(sample_rate);
                Ok(())
            }
            fn reserve_hint(&mut self, frames: usize) {
                self.hints.push(frames);
            }
            fn lost(&mut self, frames: u64) {
                self.lost.push(frames);
            }
            fn samples(&mut self, mono: &[f32]) -> Result<()> {
                self.samples.extend_from_slice(mono);
                Ok(())
            }
        }

        let stopped = std::cell::Cell::new(false);
        let stop = || stopped.get();
        let mut sink = CancelSink {
            inner: ProbeSink::default(),
            stop: &stop,
        };
        sink.format(48_000).unwrap();
        sink.reserve_hint(96_000);
        sink.lost(128);
        sink.samples(&[0.25, -0.25]).unwrap();
        assert_eq!(sink.inner.rate, Some(48_000));
        assert_eq!(sink.inner.hints, [96_000]);
        assert_eq!(sink.inner.lost, [128]);
        assert_eq!(sink.inner.samples, [0.25, -0.25]);

        stopped.set(true);
        assert_eq!(sink.samples(&[0.5]).unwrap_err().code(), "cancelled");

        // Whole-track wrapper passes reserve_hint all the way into Resample16k.
        let mut resampler_sink = CancelSink {
            inner: Resample16k::new(),
            stop: &|| false,
        };
        resampler_sink.format(16_000).unwrap();
        resampler_sink.reserve_hint(64_000);
        assert!(resampler_sink.inner.take_samples().capacity() >= 64_000);

        // RangeSink deliberately keeps its no-op reserve_hint so clipped decodes
        // stay bounded to the requested ranges.
        let mut range_sink = CancelSink {
            inner: RangeSink::new(&[], usize::MAX),
            stop: &|| false,
        };
        range_sink.format(16_000).unwrap();
        range_sink.reserve_hint(1_000_000);
        assert_eq!(range_sink.inner.resample.take_samples().capacity(), 0);
    }
}
