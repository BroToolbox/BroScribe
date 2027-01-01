//! The chunk journal (plan M4 §12.5, §14.1): the only durable path for
//! captured audio.
//!
//! Layout of one session:
//!
//! ```text
//! <journal_root>/<session-id>/session.json     manifest (atomic rewrite)
//! <journal_root>/<session-id>/session.wal      pending chunk updates
//! <journal_root>/<session-id>/mic/000000.f32   raw little-endian f32 mono
//! <journal_root>/<session-id>/system/000000.f32
//! ```
//!
//! Each track is a list of chunks of at most `chunk_seconds` at the
//! segment's device rate. The writer creates each chunk file exclusively,
//! then persists its identity and host start time in `session.json` or
//! `session.wal` before writing any samples. A crash can lose at most the
//! unflushed tail of the open chunk. [`recover`] sizes it from its file length.
//!
//! A WAL append can carry pending closes with the next chunk opening.
//! Periodic compaction and metadata changes rewrite the full manifest.
//! [`JournalWriter::defer_close_writes`] lets a chunk's frame count wait
//! briefly for the next write. The chunk file is always fsynced at close.
//!
//! Host times are nanoseconds on a monotonic clock since the session started
//! (the recorder's `Instant` anchor). One [`TimeMap`] turns them into
//! recording time by removing pause spans; chunks, language spans,
//! bookmarks, notes and live-preview timestamps all go through it.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use broscribe_core::ledger::{Mark, bytes_mark, full_bytes_mark, full_handle_mark};
use broscribe_core::schema::{TrackPause, TrackRole};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Error, Result};

/// The manifest file; core's lifecycle fences read the same name.
pub const MANIFEST_FILE: &str = broscribe_core::lifecycle::SESSION_MANIFEST;
/// Append-only chunk write-ahead log paired with `session.json` while recording.
pub const WAL_FILE: &str = broscribe_core::lifecycle::SESSION_WAL;
pub use broscribe_core::lifecycle::SESSION_MANIFEST_VERSION as MANIFEST_VERSION;
/// Compact `session.wal` into a full atomic `session.json` rewrite after this
/// many WAL append batches, bounding crash-recovery replay work.
const WAL_COMPACT_INTERVAL: usize = 60;
/// Default chunk length.
pub const CHUNK_SECONDS: f64 = 5.0;
/// A block that starts this much later than the open chunk's end starts a
/// new chunk flagged `after_gap`; finalization zero-fills the hole.
pub const GAP_NS: u64 = 2_000_000;

/// The two recorded tracks. Never mixed before analysis.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Track {
    Mic,
    System,
}

impl Track {
    pub const ALL: [Track; 2] = [Track::Mic, Track::System];

    /// Directory name and encoded track title.
    pub fn as_str(self) -> &'static str {
        match self {
            Track::Mic => "mic",
            Track::System => "system",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Track::Mic => 0,
            Track::System => 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// Capture is running (or the process died; see [`recover`]).
    Recording,
    /// Capture ended; the journal is complete and waits for the final job.
    Stopped,
}

/// Descriptive fields stored with the session and carried into the meeting.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    /// Canonical path of the library that owns this recording. Absent in
    /// older journals, whose destination cannot safely be inferred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_root: Option<PathBuf>,
    /// Detected meeting app (bundle id) when auto-recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Audio setup (`headphones`, `speakers_mic`…), detected or overridden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<String>,
    /// Language at the start; later changes are [`LanguageSpan`]s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// `title` came from meeting detection (a window title), so a matching
    /// calendar event may replace it; user-entered titles leave this false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub title_detected: bool,
    /// Echo handling chosen by the audio check (`none`, `residue_gating`,
    /// `full_aec`); the setup's default when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub echo_handling: Option<String>,
    /// The rules' setup without a remote meeting, offered for an
    /// auto-detected manual start (design §5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_person_setup: Option<String>,
    /// A meeting app held the mic at some point during the recording.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub meeting_app_seen: bool,
    /// The microphone UID the user pinned when the recording started, also
    /// when it was not connected; each mic [`Segment::device_id`] says which
    /// device was actually opened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_mic: Option<String>,
}

/// A run of chunks from one device at one rate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub index: u32,
    /// The recorder's capture-session counter for this track; one capture
    /// session may span several segments if its rate changes.
    pub generation: u32,
    /// Name of the capturing device, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// The device the recorder asked for by its stable ID (a pinned
    /// microphone); `None` when it opened the system default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    pub sample_rate: u32,
    pub started_ns: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChunkEntry {
    pub seq: u64,
    pub segment: u32,
    /// Host time of the chunk's first sample.
    pub host_start_ns: u64,
    /// Frames in the file; `None` while the chunk is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frames: Option<u64>,
    /// The chunk does not continue the previous one (capture gap, dropped
    /// blocks or a pause before it).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub after_gap: bool,
    /// Sized from its file by [`recover`] after a crash.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub recovered: bool,
    /// Created exclusively by this version's writer: listed only once that
    /// creation succeeded. Older chunks lack it and are kept in place.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub owned: bool,
    /// Identity of the file the writer created
    /// ([`broscribe_core::cleanup::file_identity`]). Recovery marks an open
    /// chunk only while that file and its content checkpoint still match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    /// Original OS file identity preserved across crash recovery even when
    /// `owned` and `file_id` are cleared on an unverified open chunk, so a
    /// subsequent retry can verify a same-inode byte restoration without
    /// granting removal ownership over an unverified file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_file_id: Option<String>,
    /// Content mark taken through the writer's (or recovery's verified)
    /// handle. Only an owned chunk with a matching mark is ever removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<Mark>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TrackJournal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_mark: Option<Mark>,
    pub segments: Vec<Segment>,
    pub chunks: Vec<ChunkEntry>,
    /// Frames lost before reaching the journal (full queues).
    #[serde(default)]
    pub dropped_frames: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseSpan {
    pub from_ns: u64,
    /// `None` while paused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_ns: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanguageSpan {
    pub at_ns: u64,
    pub language: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub at_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub at_ns: u64,
    pub text: String,
}

/// An explicit session roster decision; never inferred from live embeddings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Participant {
    pub person_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub evidence: Vec<String>,
    pub removed: bool,
}

/// `session.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionManifest {
    pub version: u32,
    pub session_id: String,
    pub state: SessionState,
    /// Process that writes the journal; a `recording` session whose owner is
    /// gone is recovered at daemon startup.
    pub owner_pid: u32,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_at: Option<DateTime<Utc>>,
    /// Host time of the stop (the end of the data for a recovered journal).
    /// Also bounds the wall-clock end of a recovered session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped_ns: Option<u64>,
    /// `user`, `disk_low`, `journal_error`, `recovered`…
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    pub chunk_seconds: f64,
    #[serde(default)]
    pub meta: SessionMeta,
    pub mic: TrackJournal,
    pub system: TrackJournal,
    #[serde(default)]
    pub pauses: Vec<PauseSpan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub track_pauses: Vec<TrackPauseSpan>,
    #[serde(default)]
    pub languages: Vec<LanguageSpan>,
    #[serde(default)]
    pub bookmarks: Vec<Bookmark>,
    #[serde(default)]
    pub notes: Vec<Note>,
    #[serde(default)]
    pub participants: Vec<Participant>,
}

/// A single-device outage on the host clock. Only whole-recording pauses
/// affect the time map.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackPauseSpan {
    pub track: Track,
    pub from_ns: u64,
    pub to_ns: Option<u64>,
}

impl SessionManifest {
    pub(crate) fn pauses_before(&self, host_ns: u64) -> usize {
        self.pauses
            .partition_point(|pause| pause.to_ns.is_some_and(|end| end <= host_ns))
    }

    pub fn track(&self, track: Track) -> &TrackJournal {
        match track {
            Track::Mic => &self.mic,
            Track::System => &self.system,
        }
    }

    pub fn track_mut(&mut self, track: Track) -> &mut TrackJournal {
        match track {
            Track::Mic => &mut self.mic,
            Track::System => &mut self.system,
        }
    }

    pub fn time_map(&self) -> TimeMap {
        TimeMap {
            pauses: self.pauses.clone(),
        }
    }

    pub fn track_pauses(&self) -> Vec<TrackPause> {
        let recording_s = |ns| recording_ns(&self.pauses, ns) as f64 / 1e9;
        self.track_pauses
            .iter()
            .map(|span| TrackPause {
                track: match span.track {
                    Track::Mic => TrackRole::Mic,
                    Track::System => TrackRole::System,
                },
                from_s: recording_s(span.from_ns),
                to_s: span.to_ns.map(recording_s),
            })
            .collect()
    }

    /// Checked wall-clock instant corresponding to `host_ns` after `started_at`.
    pub fn host_wall_time(&self, host_ns: u64) -> Option<DateTime<Utc>> {
        let delta = chrono::TimeDelta::from_std(Duration::from_nanos(host_ns)).ok()?;
        self.started_at.checked_add_signed(delta)
    }

    /// Furthest host-relative timestamp covered by the manifest's closed chunks
    /// (retaining pauses already included in host time).
    pub fn last_host_ns(&self) -> u64 {
        let mut last = 0u64;
        for track in Track::ALL {
            let journal = self.track(track);
            for chunk in &journal.chunks {
                let rate = journal
                    .segments
                    .iter()
                    .find(|s| s.index == chunk.segment)
                    .map_or(0, |s| s.sample_rate);
                if let Some(frames) = chunk.frames
                    && rate > 0
                {
                    last = last.max(
                        chunk
                            .host_start_ns
                            .saturating_add(frames_to_ns(frames, rate)),
                    );
                }
            }
        }
        last
    }

    /// The last closed (fsynced) chunk of each track.
    pub fn durable_cutoff(&self) -> Cutoff {
        let last = |t: Track| {
            self.track(t)
                .chunks
                .iter()
                .rev()
                .find(|c| c.frames.is_some())
                .map(|c| c.seq)
        };
        Cutoff {
            mic: last(Track::Mic),
            system: last(Track::System),
        }
    }
}

/// The process-now boundary (plan M4 §14.2): per track, the last chunk that
/// was durable when the snapshot was taken. A job reads only chunks up to it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cutoff {
    pub mic: Option<u64>,
    pub system: Option<u64>,
}

impl Cutoff {
    pub fn get(&self, track: Track) -> Option<u64> {
        match track {
            Track::Mic => self.mic,
            Track::System => self.system,
        }
    }
}

/// Host time → recording time, with pause spans removed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TimeMap {
    pub pauses: Vec<PauseSpan>,
}

impl TimeMap {
    /// Recording time (ns) of host time `host_ns`. Inside a pause it is the
    /// recording time at which the pause started.
    pub fn recording_ns(&self, host_ns: u64) -> u64 {
        recording_ns(&self.pauses, host_ns)
    }

    pub fn recording_s(&self, host_ns: u64) -> f64 {
        self.recording_ns(host_ns) as f64 / 1e9
    }
}

/// [`TimeMap::recording_ns`] over borrowed pause spans.
fn recording_ns(pauses: &[PauseSpan], host_ns: u64) -> u64 {
    let paused: u64 = pauses
        .iter()
        .filter(|p| p.from_ns < host_ns)
        .map(|p| {
            p.to_ns
                .unwrap_or(u64::MAX)
                .min(host_ns)
                .saturating_sub(p.from_ns)
        })
        .sum();
    host_ns - paused.min(host_ns)
}

pub fn frames_to_ns(frames: u64, rate: u32) -> u64 {
    (u128::from(frames) * 1_000_000_000 / u128::from(rate.max(1))) as u64
}

pub fn chunk_path(dir: &Path, track: Track, seq: u64) -> PathBuf {
    dir.join(track.as_str()).join(format!("{seq:06}.f32"))
}

/// `<root>/<id>`; ids are restricted to `[A-Za-z0-9_-]`.
pub fn session_dir(root: &Path, session_id: &str) -> Result<PathBuf> {
    let ok = !session_id.is_empty()
        && session_id.len() <= 128
        && session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !ok {
        return Err(Error::InvalidInput(format!(
            "invalid recording session id {session_id:?}"
        )));
    }
    Ok(root.join(session_id))
}

/// Creates a new journal folder readable only by the user (0700 on Unix): it
/// holds raw meeting audio and the cached calendar prior.
fn private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WalRecord {
    Header {
        session_id: String,
        base_sha256: String,
    },
    OpenChunk {
        track: Track,
        entry: ChunkEntry,
    },
    CloseChunk {
        track: Track,
        seq: u64,
        frames: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mark: Option<Mark>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint_mark: Option<Mark>,
    },
    RemoveEmptyChunk {
        track: Track,
        seq: u64,
    },
    AddDropped {
        track: Track,
        frames: u64,
    },
}

enum WalOutcome {
    /// No regular `session.wal` present, or WAL is foreign/unauthenticated.
    None,
    /// Authenticated WAL belonging to `manifest.session_id`, but for an older
    /// `session.json` snapshot (e.g., crash between rename and WAL unlink).
    StaleOwned(Mark),
    /// Authenticated WAL matching this exact `session.json` snapshot, replayed
    /// onto `manifest`.
    Matched(Mark),
}

/// Combined cache stamp of `session.json` and `session.wal` for live readers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestVersion {
    manifest: broscribe_core::cleanup::FileVersion,
    wal: Option<broscribe_core::cleanup::FileVersion>,
}

/// Result of inspecting a journal directory's manifest + WAL stamps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestStamp {
    /// `session.json` does not exist (`NotFound`).
    Missing,
    /// One of the files could not be safely cached (non-regular, I/O error, or
    /// coarse filesystem timestamp without subsecond resolution).
    Uncacheable,
    /// Both `session.json` and optional `session.wal` have cacheable versions.
    Version(ManifestVersion),
}

enum FileStampResult {
    Missing,
    Uncacheable,
    Present(broscribe_core::cleanup::FileVersion),
}

fn cacheable_file_version(path: &Path) -> FileStampResult {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        Ok(_) => return FileStampResult::Uncacheable,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return FileStampResult::Missing,
        Err(_) => return FileStampResult::Uncacheable,
    };
    let has_subsec = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|d| d.subsec_nanos() != 0);
    if !has_subsec {
        return FileStampResult::Uncacheable;
    }
    let Ok(file) = File::open(path) else {
        return FileStampResult::Uncacheable;
    };
    match broscribe_core::cleanup::FileVersion::from_file(&file) {
        Ok(v) => FileStampResult::Present(v),
        Err(_) => FileStampResult::Uncacheable,
    }
}

/// Inspects both `session.json` and `session.wal` to produce a cache stamp
/// safe for polling readers (such as the live-speakers worker).
pub fn manifest_stamp(dir: &Path) -> ManifestStamp {
    let manifest = match cacheable_file_version(&dir.join(MANIFEST_FILE)) {
        FileStampResult::Missing => return ManifestStamp::Missing,
        FileStampResult::Uncacheable => return ManifestStamp::Uncacheable,
        FileStampResult::Present(v) => v,
    };
    let wal = match cacheable_file_version(&dir.join(WAL_FILE)) {
        FileStampResult::Missing => None,
        FileStampResult::Uncacheable => return ManifestStamp::Uncacheable,
        FileStampResult::Present(v) => Some(v),
    };
    ManifestStamp::Version(ManifestVersion { manifest, wal })
}

/// Formats one hash-chained WAL line (`<64-hex> <json>\n`) into `buf` and
/// updates `chain` to the new 64-char hex digest.
fn append_chained_wal_line(
    buf: &mut Vec<u8>,
    scratch: &mut Vec<u8>,
    chain: &mut Option<String>,
    record: &WalRecord,
    wal_path: &Path,
) -> Result<()> {
    scratch.clear();
    serde_json::to_writer(&mut *scratch, record)
        .map_err(|e| Error::Internal(format!("serializing {}: {e}", wal_path.display())))?;
    let next_chain = broscribe_core::lifecycle::wal_chain_hash(chain.as_deref(), scratch);
    buf.extend_from_slice(next_chain.as_bytes());
    buf.push(b' ');
    buf.extend_from_slice(scratch);
    buf.push(b'\n');
    *chain = Some(next_chain);
    Ok(())
}

/// Applies `session.wal` onto `manifest` when its authenticated chained header
/// proves it belongs to this exact `session.json` snapshot. Propagates I/O
/// inspection errors, stops cleanly at the first torn/corrupt WAL line, and
/// validates record state transitions before applying them.
fn apply_wal_if_matching(
    dir: &Path,
    manifest_bytes: &[u8],
    manifest: &mut SessionManifest,
) -> Result<WalOutcome> {
    let wal_path = dir.join(WAL_FILE);
    match fs::symlink_metadata(&wal_path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return Ok(WalOutcome::None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(WalOutcome::None),
        Err(e) => return Err(Error::io_at(&wal_path, e)),
    }
    let wal_bytes = match fs::read(&wal_path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(WalOutcome::None),
        Err(e) => return Err(Error::io_at(&wal_path, e)),
    };
    apply_wal_bytes_if_matching(&wal_path, &wal_bytes, manifest_bytes, manifest)
}

fn apply_wal_bytes_if_matching(
    wal_path: &Path,
    wal_bytes: &[u8],
    manifest_bytes: &[u8],
    manifest: &mut SessionManifest,
) -> Result<WalOutcome> {
    let Some(verified) = broscribe_core::lifecycle::verify_wal_prefix(wal_bytes) else {
        return Ok(WalOutcome::None);
    };
    let Ok(WalRecord::Header {
        session_id,
        base_sha256,
    }) = serde_json::from_slice::<WalRecord>(verified.header_json)
    else {
        return Ok(WalOutcome::None);
    };
    if session_id != manifest.session_id {
        return Ok(WalOutcome::None);
    }
    let mark = full_bytes_mark(wal_bytes);
    if base_sha256 != broscribe_core::schema::sha256_hex(manifest_bytes) {
        return Ok(WalOutcome::StaleOwned(mark));
    }
    if verified.truncated {
        tracing::warn!(
            path = %wal_path.display(),
            session = %manifest.session_id,
            kept_records = verified.entries.len(),
            "stopping journal WAL replay at torn or corrupted tail"
        );
    }
    let mut records = Vec::with_capacity(verified.entries.len());
    for payload in verified.entries {
        let record: WalRecord = serde_json::from_slice(payload)
            .map_err(|e| Error::Schema(format!("{}: {e}", wal_path.display())))?;
        records.push(record);
    }
    for record in records {
        match record {
            WalRecord::Header { .. } => {
                return Err(Error::Schema(format!(
                    "{}: unexpected duplicate header record",
                    wal_path.display()
                )));
            }
            WalRecord::OpenChunk { track, entry } => {
                let journal = manifest.track_mut(track);
                if entry.frames.is_some()
                    || entry.mark.is_some()
                    || !journal.segments.iter().any(|s| s.index == entry.segment)
                    || journal.chunks.last().is_some_and(|c| c.seq >= entry.seq)
                {
                    return Err(Error::Schema(format!(
                        "{}: invalid open_chunk transition for {} seq {}",
                        wal_path.display(),
                        track.as_str(),
                        entry.seq
                    )));
                }
                journal.chunks.push(entry);
            }
            WalRecord::CloseChunk {
                track,
                seq,
                frames,
                mark,
                checkpoint_mark,
            } => {
                let journal = manifest.track_mut(track);
                let Some(entry) = journal.chunks.iter_mut().rev().find(|c| c.seq == seq) else {
                    return Err(Error::Schema(format!(
                        "{}: close_chunk for unknown {} seq {}",
                        wal_path.display(),
                        track.as_str(),
                        seq
                    )));
                };
                if entry.frames.is_some() {
                    return Err(Error::Schema(format!(
                        "{}: duplicate close_chunk for {} seq {}",
                        wal_path.display(),
                        track.as_str(),
                        seq
                    )));
                }
                entry.frames = Some(frames);
                entry.mark = mark;
                if checkpoint_mark.is_some() {
                    journal.checkpoint_mark = checkpoint_mark;
                }
            }
            WalRecord::RemoveEmptyChunk { track, seq } => {
                let journal = manifest.track_mut(track);
                let Some(pos) = journal.chunks.iter().rposition(|c| c.seq == seq) else {
                    return Err(Error::Schema(format!(
                        "{}: remove_empty_chunk for unknown {} seq {}",
                        wal_path.display(),
                        track.as_str(),
                        seq
                    )));
                };
                if journal.chunks[pos].frames.is_some() {
                    return Err(Error::Schema(format!(
                        "{}: remove_empty_chunk refused for already closed {} seq {}",
                        wal_path.display(),
                        track.as_str(),
                        seq
                    )));
                }
                journal.chunks.remove(pos);
            }
            WalRecord::AddDropped { track, frames } => {
                if frames == 0 {
                    return Err(Error::Schema(format!(
                        "{}: add_dropped with zero frames for {}",
                        wal_path.display(),
                        track.as_str()
                    )));
                }
                let journal = manifest.track_mut(track);
                journal.dropped_frames = journal.dropped_frames.saturating_add(frames);
            }
        }
    }
    Ok(WalOutcome::Matched(mark))
}

fn load_manifest_with_wal(dir: &Path) -> Result<(SessionManifest, Option<(Mark, bool)>)> {
    let path = dir.join(MANIFEST_FILE);
    for attempt in 0..4 {
        let bytes = fs::read(&path).map_err(|e| Error::io_at(&path, e))?;
        let mut manifest: SessionManifest = serde_json::from_slice(&bytes)
            .map_err(|e| Error::Schema(format!("{}: {e}", path.display())))?;
        if manifest.version != MANIFEST_VERSION {
            return Err(Error::Schema(format!(
                "{}: unsupported journal version {}",
                path.display(),
                manifest.version
            )));
        }
        match apply_wal_if_matching(dir, &bytes, &mut manifest)? {
            WalOutcome::Matched(mark) => {
                validate_sample_rates(&manifest)?;
                return Ok((manifest, Some((mark, true))));
            }
            outcome @ (WalOutcome::None | WalOutcome::StaleOwned(_)) => {
                // Re-read `session.json` to prove no concurrent compaction
                // replaced the manifest and rotated/unlinked `session.wal`
                // between our two reads. Propagate read errors and fail if
                // consistency still cannot be established after retries.
                let after = fs::read(&path).map_err(|e| Error::io_at(&path, e))?;
                if after != bytes {
                    if attempt < 3 {
                        continue;
                    }
                    return Err(Error::io_at(
                        &path,
                        std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "journal manifest changed concurrently while reading WAL",
                        ),
                    ));
                }
                let wal_info = match outcome {
                    WalOutcome::StaleOwned(mark) => Some((mark, false)),
                    _ => None,
                };
                validate_sample_rates(&manifest)?;
                return Ok((manifest, wal_info));
            }
        }
    }
    unreachable!("loop returns on final attempt")
}

pub fn load_manifest(dir: &Path) -> Result<SessionManifest> {
    load_manifest_with_wal(dir).map(|(manifest, _)| manifest)
}

pub(crate) fn validate_sample_rates(manifest: &SessionManifest) -> Result<()> {
    for track in Track::ALL {
        if let Some(segment) = manifest
            .track(track)
            .segments
            .iter()
            .find(|s| s.sample_rate == 0)
        {
            return Err(Error::Schema(format!(
                "{} segment {} has a zero sample rate",
                track.as_str(),
                segment.index
            )));
        }
    }
    Ok(())
}

pub use broscribe_ipc::recording_words::{
    JOURNAL_LIBRARY_MISMATCH as LIBRARY_MISMATCH, JOURNAL_LIBRARY_UNKNOWN as LIBRARY_UNKNOWN,
    JOURNAL_OPEN_CHUNK_MISSING as OPEN_CHUNK_MISSING,
};

/// Refuse ambiguous or foreign journals before repairing or publishing them.
pub fn check_library(manifest: &SessionManifest, canonical_root: &Path) -> Result<()> {
    match manifest.meta.library_root.as_deref() {
        Some(root) if root == canonical_root => Ok(()),
        Some(_) => Err(Error::Service {
            code: LIBRARY_MISMATCH,
            message: "the recording journal belongs to another library".into(),
        }),
        None => Err(Error::Service {
            code: LIBRARY_UNKNOWN,
            message: "the recording journal has no library identity".into(),
        }),
    }
}

/// Whether repeating a sweep against the same library cannot recover this journal.
pub fn library_blocked(code: &str) -> bool {
    matches!(code, LIBRARY_UNKNOWN | LIBRARY_MISMATCH)
}

/// Whether this journal failure waits for an explicit user action (or later
/// restart/retry) rather than periodic automatic background retry sweeps.
pub fn needs_user_resolution(code: &str) -> bool {
    matches!(
        code,
        LIBRARY_UNKNOWN | LIBRARY_MISMATCH | OPEN_CHUNK_MISSING
    )
}

/// Writes `session.json` atomically: a temp file created exclusively under a
/// unique name (an existing file is never opened, let alone truncated),
/// fsync, rename, fsync of the directory. Compact JSON keeps the growing
/// chunk lists small.
pub fn write_manifest(dir: &Path, manifest: &SessionManifest) -> Result<()> {
    write_manifest_bytes(dir, manifest).map(|_| ())
}

/// [`write_manifest`], returning `(bytes_written, sha256_hex)`.
fn write_manifest_bytes(dir: &Path, manifest: &SessionManifest) -> Result<(u64, String)> {
    let path = dir.join(MANIFEST_FILE);
    let bytes = serde_json::to_vec(manifest)
        .map_err(|e| Error::Internal(format!("serializing {}: {e}", path.display())))?;
    let sha256 = broscribe_core::schema::sha256_hex(&bytes);
    broscribe_core::fsutil::write_atomic(&path, &bytes)?;
    Ok((bytes.len() as u64, sha256))
}

/// A journal found on disk.
#[derive(Clone, Debug)]
pub struct JournalSession {
    pub dir: PathBuf,
    pub manifest: SessionManifest,
}

/// The session folders under `root` that hold a manifest. Only a failure to
/// list `root` itself is an error; a missing root holds no journals.
pub fn journal_dirs(root: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io_at(root, e)),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let dir = entry.map_err(|e| Error::io_at(root, e))?.path();
        if dir.join(MANIFEST_FILE).is_file() {
            dirs.push(dir);
        }
    }
    Ok(dirs)
}

/// Every session under `root` with a readable manifest, oldest first.
/// Unreadable ones are logged and skipped.
pub fn list_sessions(root: &Path) -> Result<Vec<JournalSession>> {
    let mut out = Vec::new();
    for dir in journal_dirs(root)? {
        match load_manifest(&dir) {
            Ok(manifest) => out.push(JournalSession { dir, manifest }),
            Err(e) => {
                tracing::warn!(dir = %dir.display(), error = %e, "unreadable recording journal")
            }
        }
    }
    out.sort_by_key(|s| s.manifest.started_at);
    Ok(out)
}

/// A journal [`recover_orphans`] could not bring to the `stopped` state. It
/// is left untouched where it is.
#[derive(Debug)]
pub struct JournalFailure {
    pub dir: PathBuf,
    pub error: Error,
}

impl JournalFailure {
    /// The manifest itself is unreadable (not JSON, not a journal, another
    /// version): retrying cannot help. Other failures are I/O on that one
    /// journal and may pass.
    pub fn corrupt(&self) -> bool {
        matches!(self.error, Error::Schema(_))
    }
}

/// What one recovery sweep found.
#[derive(Debug, Default)]
pub struct Recovery {
    /// Every journal under the root, now `stopped`, oldest first.
    pub recovered: Vec<JournalSession>,
    /// Journals that could not be recovered; they never hide the others.
    pub failed: Vec<JournalFailure>,
}

/// Runs [`recover`] on every journal under `root`. One journal failing is
/// reported in [`Recovery::failed`] and the sweep continues; only a failure
/// to list `root` is an error. A journal removed during the sweep (its job
/// finished) is neither.
pub fn recover_orphans(root: &Path, canonical_library: &Path) -> Result<Recovery> {
    let mut out = Recovery::default();
    for dir in journal_dirs(root)? {
        let result = load_manifest_with_wal(&dir).and_then(|(manifest, wal_mark)| {
            check_library(&manifest, canonical_library)?;
            recover_manifest(&dir, manifest, wal_mark)
        });
        match result {
            Ok(manifest) => out.recovered.push(JournalSession { dir, manifest }),
            Err(_) if removed(&dir) => {}
            Err(error) => out.failed.push(JournalFailure { dir, error }),
        }
    }
    out.recovered.sort_by_key(|s| s.manifest.started_at);
    Ok(out)
}

/// The journal's manifest is gone (not merely unreadable).
fn removed(dir: &Path) -> bool {
    matches!(
        fs::metadata(dir.join(MANIFEST_FILE)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

/// Brings the journal of a session whose writer died into the `stopped`
/// state: sizes open chunks from whole samples, trims torn bytes only from
/// verified chunks, drops never-created legacy entries (`file_id: None` with
/// no checkpoint proof), refuses missing created open chunks with a
/// recoverable I/O error (keeping `session.wal` and `.open-checkpoint` intact
/// so a temporarily unavailable chunk can be recovered once it returns) and
/// closes an open pause. Idempotent; a `stopped` session is returned unchanged.
pub fn recover(dir: &Path) -> Result<SessionManifest> {
    let (manifest, wal_mark) = load_manifest_with_wal(dir)?;
    recover_manifest(dir, manifest, wal_mark)
}

fn open_chunk_was_created(dir: &Path, track: Track, chunk: &ChunkEntry) -> Result<bool> {
    if chunk.file_id.is_some() {
        return Ok(true);
    }
    let proof = dir
        .join(track.as_str())
        .join(broscribe_core::cleanup::OPEN_CHUNK_PROOF);
    let meta = match fs::symlink_metadata(&proof) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Error::io_at(&proof, e)),
    };
    if !meta.file_type().is_file() {
        return Err(Error::io_at(
            &proof,
            std::io::Error::other("open chunk checkpoint path is not a regular file"),
        ));
    }
    let mut header = [0u8; 16];
    let mut file = File::open(&proof).map_err(|e| Error::io_at(&proof, e))?;
    match file.read_exact(&mut header) {
        Ok(()) => Ok(header[..8] == chunk.seq.to_le_bytes()
            && u64::from_le_bytes(header[8..16].try_into().expect("checkpoint length")) > 0),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(Error::io_at(&proof, e)),
    }
}

fn recover_manifest(
    dir: &Path,
    mut manifest: SessionManifest,
    wal_info: Option<(Mark, bool)>,
) -> Result<SessionManifest> {
    if manifest.state == SessionState::Stopped {
        if let Some((mark, matched)) = wal_info {
            if matched {
                write_manifest(dir, &manifest)?;
            } else {
                // Ensure the stopped `session.json` directory entry is durable
                // on disk (e.g. after a failed post-rename `sync_dir` in
                // `finish()`) before unlinking its fallback `session.wal`.
                broscribe_core::fsutil::sync_dir(dir)?;
            }
            if let Ok(Some(store)) = broscribe_core::cleanup::StoreRoot::open(dir) {
                let _ = store.remove_file(&dir.join(WAL_FILE), &mark);
            }
        }
        return Ok(manifest);
    }
    // Check that every created open chunk is a reachable regular file before
    // mutating any file or retiring `session.wal`: a temporarily unavailable
    // chunk must not be silently dropped into silence, and an ambiguous
    // non-regular replacement (directory, symlink, etc.) must fail
    // conservatively as `Error::Io` without enabling partial rescue or
    // touching WAL/originals.
    let mut missing_open: Option<PathBuf> = None;
    for track in Track::ALL {
        for chunk in &manifest.track(track).chunks {
            if chunk.frames.is_none() {
                let path = chunk_path(dir, track, chunk.seq);
                match fs::symlink_metadata(&path) {
                    Ok(meta) => {
                        if !meta.file_type().is_file() {
                            return Err(Error::io_at(
                                &path,
                                std::io::Error::other(
                                    "open recording chunk path is not a regular file",
                                ),
                            ));
                        }
                        let file = File::open(&path).map_err(|e| Error::io_at(&path, e))?;
                        if !file
                            .metadata()
                            .map_err(|e| Error::io_at(&path, e))?
                            .is_file()
                        {
                            return Err(Error::io_at(
                                &path,
                                std::io::Error::other(
                                    "open recording chunk path is not a regular file",
                                ),
                            ));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        if open_chunk_was_created(dir, track, chunk)? {
                            missing_open.get_or_insert(path);
                        }
                    }
                    Err(e) => return Err(Error::io_at(&path, e)),
                }
            }
        }
    }
    if let Some(path) = missing_open {
        return Err(Error::Service {
            code: OPEN_CHUNK_MISSING,
            message: format!(
                "created open recording chunk is missing at {}; originals were left untouched",
                path.display()
            ),
        });
    }
    let session_identity = broscribe_core::cleanup::FileIdentity::from_dir(dir).ok();
    for track in Track::ALL {
        let journal = manifest.track_mut(track);
        let mut kept = Vec::with_capacity(journal.chunks.len());
        for mut chunk in journal.chunks.drain(..) {
            if chunk.frames.is_none() {
                let path = chunk_path(dir, track, chunk.seq);
                let meta = match fs::symlink_metadata(&path) {
                    Ok(m) => {
                        if !m.file_type().is_file() {
                            return Err(Error::io_at(
                                &path,
                                std::io::Error::other(
                                    "open recording chunk path is not a regular file",
                                ),
                            ));
                        }
                        m
                    }
                    Err(e)
                        if e.kind() == std::io::ErrorKind::NotFound
                            && !open_chunk_was_created(dir, track, &chunk)? =>
                    {
                        continue;
                    }
                    Err(e) => return Err(Error::io_at(&path, e)),
                };
                if chunk.original_file_id.is_none() && chunk.owned {
                    chunk.original_file_id = chunk.file_id.clone();
                }
                // A crash can leave audio ahead of its checkpoint. Recover
                // its usable frames but retain any file we cannot verify.
                let frames = match recover_created_chunk(&path, &chunk, &meta, session_identity)? {
                    Some((frames, mark, checkpoint_mark)) => {
                        chunk.mark = Some(mark);
                        if let Some(cp) = checkpoint_mark {
                            journal.checkpoint_mark = Some(cp);
                        }
                        frames
                    }
                    None => {
                        tracing::warn!(path = %path.display(), "retaining unverified open recording chunk");
                        chunk.owned = false;
                        chunk.file_id = None;
                        chunk.mark = None;
                        meta.len() / 4
                    }
                };
                chunk.frames = Some(frames);
                chunk.recovered = true;
            }
            kept.push(chunk);
        }
        journal.chunks = kept;
    }
    let last_ns = manifest.last_host_ns();
    for pause in &mut manifest.pauses {
        if pause.to_ns.is_none() {
            pause.to_ns = Some(last_ns.max(pause.from_ns));
        }
    }
    for pause in &mut manifest.track_pauses {
        pause.to_ns.get_or_insert(last_ns.max(pause.from_ns));
    }
    manifest.state = SessionState::Stopped;
    let end_ns = *manifest.stopped_ns.get_or_insert(last_ns);
    if manifest.stop_reason.is_none() {
        manifest.stop_reason = Some("recovered".into());
    }
    manifest.stopped_at = Some(manifest.host_wall_time(end_ns).unwrap_or_else(Utc::now));
    write_manifest(dir, &manifest)?;
    if let Some((mark, _)) = wal_info
        && let Ok(Some(store)) = broscribe_core::cleanup::StoreRoot::open(dir)
    {
        let _ = store.remove_file(&dir.join(WAL_FILE), &mark);
    }
    Ok(manifest)
}

/// Recover the original open file once its checkpointed prefix is verified
/// (or it is an untouched 0-byte chunk matching its recorded `file_id`).
fn recover_created_chunk(
    path: &Path,
    chunk: &ChunkEntry,
    meta: &fs::Metadata,
    session_identity: Option<broscribe_core::cleanup::FileIdentity>,
) -> Result<Option<(u64, Mark, Option<Mark>)>> {
    let Some(expected) = chunk
        .file_id
        .as_deref()
        .filter(|_| chunk.owned)
        .and_then(broscribe_core::cleanup::FileIdentity::from_journal)
    else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Ok(None);
    }
    let needs_trim = !meta.len().is_multiple_of(4);
    let mut file = if needs_trim {
        match OpenOptions::new().read(true).write(true).open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(None),
            Err(e) => return Err(Error::io_at(path, e)),
        }
    } else {
        match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(None),
            Err(e) => return Err(Error::io_at(path, e)),
        }
    };
    let actual = broscribe_core::cleanup::FileIdentity::from_file(&file)
        .map_err(|e| Error::io_at(path, e))?;
    let matches = session_identity.map_or(actual == expected, |container| {
        actual.matches_persisted(expected, container)
    });
    if !matches {
        return Ok(None);
    }
    let proof = path.with_file_name(broscribe_core::cleanup::OPEN_CHUNK_PROOF);
    let mut stamp = [0; 48];
    let len = file.metadata().map_err(|e| Error::io_at(path, e))?.len();
    if len == 0 {
        // A genuinely empty open chunk has no checkpoint claiming audio for
        // this sequence number; if `.open-checkpoint` is unreadable,
        // non-regular, or records `prefix_len > 0` for `chunk.seq`, the chunk
        // was truncated after audio was written and must stay unverified.
        match fs::symlink_metadata(&proof) {
            Ok(m) if m.file_type().is_file() => {
                let Ok(mut f) = File::open(&proof) else {
                    return Ok(None);
                };
                if f.read_exact(&mut stamp).is_err() {
                    return Ok(None);
                }
                let prefix_len =
                    u64::from_le_bytes(stamp[8..16].try_into().expect("checkpoint length"));
                if stamp[..8] == chunk.seq.to_le_bytes() && prefix_len > 0 {
                    return Ok(None);
                }
            }
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Ok(None),
        }
        if needs_trim {
            broscribe_core::fsutil::sync_file(&file).map_err(|e| Error::io_at(path, e))?;
        }
        return Ok(Some((0, full_bytes_mark(&[]), None)));
    }
    if !broscribe_core::cleanup::regular_file(&proof).unwrap_or(false)
        || File::open(proof)
            .and_then(|mut proof| proof.read_exact(&mut stamp))
            .is_err()
        || stamp[..8] != chunk.seq.to_le_bytes()
    {
        return Ok(None);
    }
    let prefix_len = u64::from_le_bytes(stamp[8..16].try_into().expect("checkpoint length"));
    if prefix_len == 0 || !prefix_len.is_multiple_of(4) || prefix_len > len {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(len)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io_at(path, e))?;
    if bytes.len() as u64 != len || stamp[16..] != Sha256::digest(&bytes[..prefix_len as usize])[..]
    {
        return Ok(None);
    }
    let frames = len / 4;
    if !len.is_multiple_of(4) {
        if !needs_trim {
            return Ok(None);
        }
        file.set_len(frames * 4)
            .map_err(|e| Error::io_at(path, e))?;
        bytes.truncate((frames * 4) as usize);
        broscribe_core::fsutil::sync_file(&file).map_err(|e| Error::io_at(path, e))?;
    }
    Ok(Some((
        frames,
        full_bytes_mark(&bytes),
        Some(bytes_mark(&stamp)),
    )))
}

/// Captures the exact on-disk state of a recovery/partial journal (directory
/// identity, currently absent listed chunks, and every regular file's OS
/// identity and full-file content mark) without mutating disk, returning both
/// the proof to persist in `DiscardIntent` and its 64-hex preview token.
pub fn capture_discard_proof(
    dir: &Path,
    session_id: &str,
    library_root: &Path,
) -> Result<(broscribe_core::cleanup::DiscardJournalProof, String)> {
    let manifest = load_manifest(dir)?;
    if manifest.session_id != session_id {
        return Err(Error::Schema(format!(
            "journal manifest session {} does not match {session_id}",
            manifest.session_id
        )));
    }
    check_library(&manifest, library_root)?;
    let dir_id =
        broscribe_core::cleanup::FileIdentity::from_dir(dir).map_err(|e| Error::io_at(dir, e))?;
    let mut missing_paths = Vec::new();
    for track in Track::ALL {
        for chunk in &manifest.track(track).chunks {
            let rel = PathBuf::from(track.as_str()).join(format!("{:06}.f32", chunk.seq));
            let full = dir.join(&rel);
            if !broscribe_core::cleanup::present(&full)?
                && (chunk.frames.is_some() || open_chunk_was_created(dir, track, chunk)?)
            {
                missing_paths.push(rel);
            }
        }
    }
    missing_paths.sort();
    missing_paths.dedup();

    let mut files = Vec::new();
    let mut record_file = |rel: PathBuf, full: &Path| -> Result<()> {
        let meta = fs::symlink_metadata(full).map_err(|e| Error::io_at(full, e))?;
        if !meta.file_type().is_file() {
            return Err(Error::io_at(
                full,
                std::io::Error::other("journal entry is not a regular file"),
            ));
        }
        let mut file = File::open(full).map_err(|e| Error::io_at(full, e))?;
        if !file
            .metadata()
            .map_err(|e| Error::io_at(full, e))?
            .is_file()
        {
            return Err(Error::io_at(
                full,
                std::io::Error::other("journal entry is not a regular file"),
            ));
        }
        let file_id = broscribe_core::cleanup::FileIdentity::from_file(&file)
            .map_err(|e| Error::io_at(full, e))?;
        let mark = broscribe_core::ledger::full_handle_mark(full, &mut file)?;
        files.push(broscribe_core::cleanup::DiscardJournalFile {
            rel_path: rel,
            file_id,
            mark,
        });
        Ok(())
    };
    let mut entries = broscribe_core::cleanup::entries(dir)?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name();
        let full = dir.join(&name);
        let meta = fs::symlink_metadata(&full).map_err(|e| Error::io_at(&full, e))?;
        if meta.file_type().is_dir() && matches!(name.to_str(), Some("mic" | "system")) {
            let mut sub_entries = broscribe_core::cleanup::entries(&full)?;
            sub_entries.sort_by_key(fs::DirEntry::file_name);
            for sub in sub_entries {
                let leaf = sub.file_name();
                let sub_full = full.join(&leaf);
                record_file(PathBuf::from(&name).join(&leaf), &sub_full)?;
            }
        } else {
            record_file(PathBuf::from(&name), &full)?;
        }
    }
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    let proof = broscribe_core::cleanup::DiscardJournalProof {
        session_id: session_id.to_owned(),
        library_root: library_root.to_path_buf(),
        dir_id,
        missing_paths,
        files,
    };
    let token = proof.token()?;
    Ok((proof, token))
}

fn read_checkpoint_for_seq(path: &Path, seq: u64) -> Option<(u64, [u8; 32])> {
    let proof = path.with_file_name(broscribe_core::cleanup::OPEN_CHUNK_PROOF);
    let mut stamp = [0u8; 48];
    if !broscribe_core::cleanup::regular_file(&proof).unwrap_or(false)
        || File::open(&proof)
            .and_then(|mut f| f.read_exact(&mut stamp))
            .is_err()
        || stamp[..8] != seq.to_le_bytes()
    {
        return None;
    }
    let prefix_len = u64::from_le_bytes(stamp[8..16].try_into().expect("checkpoint length"));
    (prefix_len > 0 && prefix_len.is_multiple_of(4))
        .then(|| (prefix_len, stamp[16..].try_into().expect("digest")))
}

fn open_verified_regular_chunk(path: &Path, expected_len: u64) -> Result<Option<File>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() && meta.len() == expected_len => {
            Ok(Some(File::open(path).map_err(|e| Error::io_at(path, e))?))
        }
        Ok(_) => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

/// Re-evaluates a previously recovered open chunk on disk against an already
/// saved partial chunk's frame count and full-file digest when the user
/// restored the exact original bytes to the exact original inode after an
/// earlier regressive recovery wrote `Stopped`.
pub fn verify_restored_same_inode_chunk(
    dir: &Path,
    track: Track,
    chunk: &ChunkEntry,
    prior: &broscribe_core::schema::SavedPartialChunk,
) -> Result<Option<Mark>> {
    let Some(expected_sha) = prior.sha256.as_deref() else {
        return Ok(None);
    };
    let Some(expected_id) = chunk
        .original_file_id
        .as_deref()
        .or(chunk.file_id.as_deref())
        .and_then(broscribe_core::cleanup::FileIdentity::from_journal)
    else {
        return Ok(None);
    };
    let path = chunk_path(dir, track, chunk.seq);
    let expected_len = prior.frames.saturating_mul(4);
    let Some(mut file) = open_verified_regular_chunk(&path, expected_len)? else {
        return Ok(None);
    };
    let dir_id =
        broscribe_core::cleanup::FileIdentity::from_dir(dir).map_err(|e| Error::io_at(dir, e))?;
    let actual_id = broscribe_core::cleanup::FileIdentity::from_file(&file)
        .map_err(|e| Error::io_at(&path, e))?;
    if !actual_id.matches_persisted(expected_id, dir_id) {
        return Ok(None);
    }
    if expected_len > 0 {
        let Some((prefix_len, digest)) = read_checkpoint_for_seq(&path, chunk.seq) else {
            return Ok(None);
        };
        if prefix_len > expected_len {
            return Ok(None);
        }
        let mut prefix = vec![0u8; prefix_len as usize];
        file.read_exact(&mut prefix)
            .map_err(|e| Error::io_at(&path, e))?;
        if digest != Sha256::digest(&prefix)[..] {
            return Ok(None);
        }
    }
    let full_mark = broscribe_core::ledger::full_handle_mark(&path, &mut file)?;
    let expected_mark = Mark::FullFile {
        len: expected_len,
        sha256: expected_sha.to_owned(),
    };
    Ok((full_mark == expected_mark).then_some(full_mark))
}

/// Verifies a previously missing open chunk returned on its recorded original
/// inode using the original identity and `.open-checkpoint` prefix proof rules,
/// without mutating disk or granting removal authority.
pub fn verify_restored_original_open_chunk(
    dir: &Path,
    track: Track,
    chunk: &ChunkEntry,
) -> Result<Option<(u64, Mark)>> {
    let Some(expected_id) = chunk
        .original_file_id
        .as_deref()
        .or(chunk.file_id.as_deref())
        .and_then(broscribe_core::cleanup::FileIdentity::from_journal)
    else {
        return Ok(None);
    };
    let path = chunk_path(dir, track, chunk.seq);
    let Some((prefix_len, digest)) = read_checkpoint_for_seq(&path, chunk.seq)
        .filter(|(len, _)| *len > 0 && len.is_multiple_of(4))
    else {
        return Ok(None);
    };
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_file() => m,
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(Error::io_at(&path, e)),
    };
    let mut file = File::open(&path).map_err(|e| Error::io_at(&path, e))?;
    let len = file.metadata().map_err(|e| Error::io_at(&path, e))?.len();
    if len != meta.len() || len < prefix_len || !len.is_multiple_of(4) {
        return Ok(None);
    }
    let dir_id =
        broscribe_core::cleanup::FileIdentity::from_dir(dir).map_err(|e| Error::io_at(dir, e))?;
    let actual_id = broscribe_core::cleanup::FileIdentity::from_file(&file)
        .map_err(|e| Error::io_at(&path, e))?;
    if !actual_id.matches_persisted(expected_id, dir_id) {
        return Ok(None);
    }
    let mut prefix = vec![0u8; prefix_len as usize];
    file.read_exact(&mut prefix)
        .map_err(|e| Error::io_at(&path, e))?;
    if digest != Sha256::digest(&prefix)[..] {
        return Ok(None);
    }
    let full_mark = broscribe_core::ledger::full_handle_mark(&path, &mut file)?;
    Ok((full_mark.byte_len() == Some(len)).then_some((len / 4, full_mark)))
}

/// Verifies that a regular chunk file restored onto a new inode (for example
/// by copying from a backup) is covered in full by its track's 48-byte
/// `.open-checkpoint` digest. Proves content integrity only; never grants
/// ownership or removal rights over the copied file. Bind each subsequent
/// read to the same bytes that passed the checkpoint check.
pub fn verify_checkpoint_covered_copy(
    dir: &Path,
    track: Track,
    seq: u64,
    expected_frames: u64,
) -> Result<Option<Mark>> {
    let expected_len = expected_frames.saturating_mul(4);
    let path = chunk_path(dir, track, seq);
    let Some((prefix_len, digest)) = read_checkpoint_for_seq(&path, seq) else {
        return Ok(None);
    };
    if expected_frames == 0 || prefix_len != expected_len {
        return Ok(None);
    }
    let Some(mut file) = open_verified_regular_chunk(&path, expected_len)? else {
        return Ok(None);
    };
    let mut bytes = Vec::with_capacity(expected_len as usize);
    (&mut file)
        .take(expected_len)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::io_at(&path, e))?;
    Ok(
        (bytes.len() as u64 == expected_len && digest == Sha256::digest(&bytes)[..])
            .then(|| full_bytes_mark(&bytes)),
    )
}

/// Read-only preview of a confirmed partial rescue for a recording journal
/// missing one or more created open chunks.
#[derive(Clone, Debug, PartialEq)]
pub struct PartialRescuePreview {
    pub session_id: String,
    pub preview_token: String,
    pub missing_chunks: Vec<broscribe_core::schema::MissingAudioGap>,
    pub recoverable_frames: u64,
    pub recoverable_duration_s: f64,
    pub tracks_present: Vec<broscribe_core::schema::TrackRole>,
}

/// In-memory partial recovery result produced without mutating any file on
/// disk (`session.json`, `session.wal`, `.open-checkpoint`, and `.f32` files
/// all remain untouched).
#[derive(Clone, Debug)]
pub struct PartialRescueRecovered {
    pub manifest: SessionManifest,
    pub preview: PartialRescuePreview,
    pub chunks: Vec<broscribe_core::schema::SavedPartialChunk>,
}

fn full_mark_sha256(mark: &Mark) -> Option<String> {
    match mark {
        Mark::FullFile { sha256, .. } => Some(sha256.clone()),
        Mark::File { sha256, .. } if mark.is_full_content() => Some(sha256.clone()),
        _ => None,
    }
}

fn track_role(track: Track) -> broscribe_core::schema::TrackRole {
    match track {
        Track::Mic => broscribe_core::schema::TrackRole::Mic,
        Track::System => broscribe_core::schema::TrackRole::System,
    }
}

type FileEvidence = (broscribe_core::cleanup::FileIdentity, Mark);

fn read_regular_file_evidence(path: &Path) -> Result<(Vec<u8>, FileEvidence)> {
    let meta = fs::symlink_metadata(path).map_err(|e| Error::io_at(path, e))?;
    if !meta.file_type().is_file() {
        return Err(Error::io_at(
            path,
            std::io::Error::other("recording journal path is not a regular file"),
        ));
    }
    let mut file = File::open(path).map_err(|e| Error::io_at(path, e))?;
    let file_meta = file.metadata().map_err(|e| Error::io_at(path, e))?;
    if !file_meta.is_file() {
        return Err(Error::io_at(
            path,
            std::io::Error::other("recording journal path is not a regular file"),
        ));
    }
    let identity = broscribe_core::cleanup::FileIdentity::from_file(&file)
        .map_err(|e| Error::io_at(path, e))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| Error::io_at(path, e))?;
    let mark = full_bytes_mark(&bytes);
    Ok((bytes, (identity, mark)))
}

fn read_checkpoint_evidence(
    dir: &Path,
    track: Track,
) -> Result<(Option<[u8; 48]>, Option<FileEvidence>)> {
    let proof = dir
        .join(track.as_str())
        .join(broscribe_core::cleanup::OPEN_CHUNK_PROOF);
    let meta = match fs::symlink_metadata(&proof) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((None, None)),
        Err(e) => return Err(Error::io_at(&proof, e)),
    };
    if !meta.file_type().is_file() {
        return Err(Error::io_at(
            &proof,
            std::io::Error::other("open chunk checkpoint path is not a regular file"),
        ));
    }
    let (bytes, evidence) = read_regular_file_evidence(&proof)?;
    let stamp = (bytes.len() == 48).then(|| {
        let mut stamp = [0u8; 48];
        stamp.copy_from_slice(&bytes);
        stamp
    });
    Ok((stamp, Some(evidence)))
}

/// Strictly read-only check of whether a recording journal belonging to
/// `canonical_library` is currently missing one or more created open chunks
/// (even if zero recoverable audio remains, so Discard remains available).
/// Ambiguous non-regular or unreadable open chunks fail conservatively with
/// `Error::Io`.
pub fn has_missing_created_open_chunk(dir: &Path, canonical_library: &Path) -> Result<bool> {
    let (manifest, _) = load_manifest_with_wal(dir)?;
    check_library(&manifest, canonical_library)?;
    if manifest.state != SessionState::Recording {
        return Ok(false);
    }
    let mut missing = false;
    for track in Track::ALL {
        for chunk in &manifest.track(track).chunks {
            if chunk.frames.is_none() {
                let path = chunk_path(dir, track, chunk.seq);
                match fs::symlink_metadata(&path) {
                    Ok(meta) => {
                        if !meta.file_type().is_file() {
                            return Err(Error::io_at(
                                &path,
                                std::io::Error::other(
                                    "open recording chunk path is not a regular file",
                                ),
                            ));
                        }
                        let file = File::open(&path).map_err(|e| Error::io_at(&path, e))?;
                        if !file
                            .metadata()
                            .map_err(|e| Error::io_at(&path, e))?
                            .is_file()
                        {
                            return Err(Error::io_at(
                                &path,
                                std::io::Error::other(
                                    "open recording chunk path is not a regular file",
                                ),
                            ));
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        if open_chunk_was_created(dir, track, chunk)? {
                            missing = true;
                        }
                    }
                    Err(e) => return Err(Error::io_at(&path, e)),
                }
            }
        }
    }
    Ok(missing)
}

/// Inspects a recording journal strictly read-only to build a confirmation
/// preview for saving remaining audio without missing created open chunks.
///
/// Binds `preview_token` to the journal directory identity, `session.json` and
/// `session.wal` identities and full-file marks, `.open-checkpoint` identities
/// and marks, the missing chunk descriptors, AND the OS identity and full-file
/// mark of every remaining chunk on disk so any change between preview and
/// worker execution fails with `preview_changed`. Any ambiguous read/metadata
/// error fails conservatively.
pub fn inspect_partial_rescue(
    dir: &Path,
    canonical_library: &Path,
) -> Result<PartialRescuePreview> {
    Ok(build_partial_rescue(dir, canonical_library)?.preview)
}

/// Re-verifies the exact confirmed `expected_token` strictly read-only and
/// builds an in-memory partial [`SessionManifest`] with the missing created
/// open chunks omitted, leaving all journal files untouched on disk.
///
/// Library ownership mismatches (`LIBRARY_MISMATCH` / `LIBRARY_UNKNOWN`) are
/// preserved; any divergence from the previewed state (returned chunk,
/// additional absence, byte change in closed/open chunk, checkpoint/manifest/
/// WAL/directory mutation, lost read permission, or zero remaining audio)
/// fails with `preview_changed`.
pub fn recover_partial_in_memory(
    dir: &Path,
    canonical_library: &Path,
    expected_token: &str,
) -> Result<PartialRescueRecovered> {
    match build_partial_rescue(dir, canonical_library) {
        Ok(recovered) => {
            if recovered.preview.preview_token != expected_token {
                return Err(broscribe_core::confirmation::changed());
            }
            Ok(recovered)
        }
        Err(
            error @ Error::Service {
                code: LIBRARY_MISMATCH | LIBRARY_UNKNOWN,
                ..
            },
        ) => Err(error),
        Err(_) => Err(broscribe_core::confirmation::changed()),
    }
}

fn build_partial_rescue(dir: &Path, canonical_library: &Path) -> Result<PartialRescueRecovered> {
    #[derive(serde::Serialize)]
    struct RemainingEvidence {
        track: broscribe_core::schema::TrackRole,
        seq: u64,
        identity: broscribe_core::cleanup::FileIdentity,
        mark: Mark,
    }
    #[derive(serde::Serialize)]
    struct PartialTokenPayload<'a> {
        session_id: &'a str,
        canonical_library: &'a Path,
        dir_identity: broscribe_core::cleanup::FileIdentity,
        manifest_evidence: FileEvidence,
        wal_evidence: Option<FileEvidence>,
        checkpoint_evidence: [Option<FileEvidence>; 2],
        missing_chunks: &'a [broscribe_core::schema::MissingAudioGap],
        remaining_chunks: &'a [RemainingEvidence],
    }

    let dir_identity =
        broscribe_core::cleanup::FileIdentity::from_dir(dir).map_err(|e| Error::io_at(dir, e))?;
    let manifest_path = dir.join(MANIFEST_FILE);
    let (manifest_bytes, manifest_evidence) = read_regular_file_evidence(&manifest_path)?;
    let mut manifest: SessionManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| Error::Schema(format!("{}: {e}", manifest_path.display())))?;
    if manifest.version != MANIFEST_VERSION {
        return Err(Error::Schema(format!(
            "{}: unsupported journal version {}",
            manifest_path.display(),
            manifest.version
        )));
    }
    let wal_path = dir.join(WAL_FILE);
    let wal_evidence = match fs::symlink_metadata(&wal_path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(Error::io_at(
                    &wal_path,
                    std::io::Error::other("journal WAL path is not a regular file"),
                ));
            }
            let (wal_bytes, evidence) = read_regular_file_evidence(&wal_path)?;
            match apply_wal_bytes_if_matching(
                &wal_path,
                &wal_bytes,
                &manifest_bytes,
                &mut manifest,
            )? {
                WalOutcome::Matched(_) | WalOutcome::StaleOwned(_) => {}
                WalOutcome::None => {
                    return Err(Error::Schema(format!(
                        "{}: journal WAL header is invalid or does not match this session",
                        wal_path.display()
                    )));
                }
            }
            Some(evidence)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(Error::io_at(&wal_path, e)),
    };
    validate_sample_rates(&manifest)?;
    check_library(&manifest, canonical_library)?;
    if manifest.state != SessionState::Recording {
        return Err(Error::Service {
            code: "journal_not_missing_open_chunk",
            message: "The recording journal is already stopped; run normal recovery instead."
                .into(),
        });
    }
    let time_map = manifest.time_map();

    let mut checkpoint_stamps: [Option<[u8; 48]>; 2] = [None, None];
    let mut checkpoint_evidence: [Option<FileEvidence>; 2] = [None, None];
    for track in Track::ALL {
        let (stamp, evidence) = read_checkpoint_evidence(dir, track)?;
        checkpoint_stamps[track.index()] = stamp;
        checkpoint_evidence[track.index()] = evidence;
    }

    let mut missing_chunks = Vec::new();
    let mut remaining_chunks = Vec::new();
    let mut recovered_chunks = Vec::new();
    let mut tracks_present = Vec::new();
    let mut any_missing_open = false;

    for track in Track::ALL {
        let rates: std::collections::HashMap<u32, u32> = manifest
            .track(track)
            .segments
            .iter()
            .map(|seg| (seg.index, seg.sample_rate))
            .collect();
        let last_seq = manifest.track(track).chunks.last().map(|c| c.seq);
        let role = track_role(track);
        let journal = manifest.track_mut(track);
        let mut kept = Vec::with_capacity(journal.chunks.len());
        let mut track_has_audio = false;

        let mut gap = false;
        for mut chunk in journal.chunks.drain(..) {
            let path = chunk_path(dir, track, chunk.seq);
            let open_known_min = |seq: u64, segment: u32| {
                checkpoint_stamps[track.index()].and_then(|stamp| {
                    if stamp[..8] != seq.to_le_bytes() {
                        return None;
                    }
                    let prefix_len =
                        u64::from_le_bytes(stamp[8..16].try_into().expect("checkpoint length"));
                    let rate = rates.get(&segment).copied().unwrap_or(0);
                    (prefix_len > 0 && prefix_len.is_multiple_of(4) && rate > 0)
                        .then(|| (prefix_len / 4) as f64 / f64::from(rate))
                })
            };
            if chunk.frames.is_none() {
                let meta = match fs::symlink_metadata(&path) {
                    Ok(meta) => meta,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        if open_chunk_was_created(dir, track, &chunk)? {
                            any_missing_open = true;
                            missing_chunks.push(broscribe_core::schema::MissingAudioGap {
                                track: role,
                                seq: chunk.seq,
                                at_s: time_map.recording_s(chunk.host_start_ns),
                                at_end: Some(chunk.seq) == last_seq,
                                known_min_duration_s: open_known_min(chunk.seq, chunk.segment),
                            });
                            gap = true;
                        }
                        continue;
                    }
                    Err(e) => return Err(Error::io_at(&path, e)),
                };
                if !meta.file_type().is_file() {
                    return Err(Error::io_at(
                        &path,
                        std::io::Error::other("open recording chunk path is not a regular file"),
                    ));
                }
                let mut file = File::open(&path).map_err(|e| Error::io_at(&path, e))?;
                let file_meta = file.metadata().map_err(|e| Error::io_at(&path, e))?;
                if !file_meta.is_file() {
                    return Err(Error::io_at(
                        &path,
                        std::io::Error::other("open recording chunk path is not a regular file"),
                    ));
                }
                let identity = broscribe_core::cleanup::FileIdentity::from_file(&file)
                    .map_err(|e| Error::io_at(&path, e))?;
                let full_mark = broscribe_core::ledger::full_handle_mark(&path, &mut file)?;
                remaining_chunks.push(RemainingEvidence {
                    track: role,
                    seq: chunk.seq,
                    identity,
                    mark: full_mark.clone(),
                });
                let len = file_meta.len();
                let frames = len / 4;
                // In-memory recovery only: keep chunk usable without mutating
                // disk; never treat as verified unless identity + checkpoint
                // match cleanly.
                let expected = chunk
                    .file_id
                    .as_deref()
                    .filter(|_| chunk.owned)
                    .and_then(broscribe_core::cleanup::FileIdentity::from_journal);
                let id_matches =
                    expected.is_some_and(|exp| identity.matches_persisted(exp, dir_identity));
                let verified_in_mem = if !id_matches {
                    false
                } else if len == 0 {
                    checkpoint_stamps[track.index()].is_none_or(|stamp| {
                        let prefix_len =
                            u64::from_le_bytes(stamp[8..16].try_into().expect("checkpoint length"));
                        !(stamp[..8] == chunk.seq.to_le_bytes() && prefix_len > 0)
                    })
                } else if let Some(stamp) = checkpoint_stamps[track.index()] {
                    let prefix_len =
                        u64::from_le_bytes(stamp[8..16].try_into().expect("checkpoint length"));
                    if stamp[..8] == chunk.seq.to_le_bytes()
                        && prefix_len > 0
                        && prefix_len.is_multiple_of(4)
                        && prefix_len <= len
                        && len.is_multiple_of(4)
                    {
                        let mut prefix = vec![0u8; prefix_len as usize];
                        file.rewind().map_err(|e| Error::io_at(&path, e))?;
                        file.read_exact(&mut prefix)
                            .map_err(|e| Error::io_at(&path, e))?;
                        stamp[16..] == Sha256::digest(&prefix)[..]
                    } else {
                        false
                    }
                } else {
                    false
                };
                if len == 0 && !verified_in_mem {
                    // Truncated or replaced 0-byte open chunk after a non-empty
                    // checkpoint: disclose as missing rather than silently
                    // treating it as a verified empty chunk.
                    any_missing_open = true;
                    missing_chunks.push(broscribe_core::schema::MissingAudioGap {
                        track: role,
                        seq: chunk.seq,
                        at_s: time_map.recording_s(chunk.host_start_ns),
                        at_end: Some(chunk.seq) == last_seq,
                        known_min_duration_s: open_known_min(chunk.seq, chunk.segment),
                    });
                    gap = true;
                    continue;
                }
                if frames > 0 {
                    track_has_audio = true;
                }
                let sha256 = if verified_in_mem {
                    chunk.mark = Some(full_mark.clone());
                    full_mark_sha256(&full_mark)
                } else {
                    chunk.owned = false;
                    chunk.file_id = None;
                    chunk.mark = None;
                    None
                };
                chunk.frames = Some(frames);
                chunk.recovered = true;
                chunk.after_gap |= std::mem::take(&mut gap);
                recovered_chunks.push(broscribe_core::schema::SavedPartialChunk {
                    track: role,
                    seq: chunk.seq,
                    frames,
                    sha256,
                });
                kept.push(chunk);
            } else {
                let meta = fs::symlink_metadata(&path).map_err(|e| Error::io_at(&path, e))?;
                if !meta.file_type().is_file() {
                    return Err(Error::io_at(
                        &path,
                        std::io::Error::other("recording chunk path is not a regular file"),
                    ));
                }
                let mut file = File::open(&path).map_err(|e| Error::io_at(&path, e))?;
                let file_meta = file.metadata().map_err(|e| Error::io_at(&path, e))?;
                if !file_meta.is_file() {
                    return Err(Error::io_at(
                        &path,
                        std::io::Error::other("recording chunk path is not a regular file"),
                    ));
                }
                let identity = broscribe_core::cleanup::FileIdentity::from_file(&file)
                    .map_err(|e| Error::io_at(&path, e))?;
                let full_mark = broscribe_core::ledger::full_handle_mark(&path, &mut file)?;
                remaining_chunks.push(RemainingEvidence {
                    track: role,
                    seq: chunk.seq,
                    identity,
                    mark: full_mark.clone(),
                });
                let frames = chunk.frames.unwrap_or(0);
                if frames > 0
                    && let Some(mark) = &chunk.mark
                {
                    if !mark.is_file() {
                        return Err(Error::Schema(format!(
                            "{} has an invalid chunk mark",
                            path.display()
                        )));
                    }
                    let mark_ok = if mark.is_full_file() {
                        *mark == full_mark
                    } else {
                        mark.matches_handle(&path, &mut file)?
                    };
                    if !mark_ok {
                        let rate = rates.get(&chunk.segment).copied().unwrap_or(0);
                        missing_chunks.push(broscribe_core::schema::MissingAudioGap {
                            track: role,
                            seq: chunk.seq,
                            at_s: time_map.recording_s(chunk.host_start_ns),
                            at_end: Some(chunk.seq) == last_seq,
                            known_min_duration_s: (rate > 0)
                                .then(|| frames as f64 / f64::from(rate)),
                        });
                        gap = true;
                        continue;
                    }
                }
                if frames > 0 {
                    track_has_audio = true;
                }
                chunk.after_gap |= std::mem::take(&mut gap);
                recovered_chunks.push(broscribe_core::schema::SavedPartialChunk {
                    track: role,
                    seq: chunk.seq,
                    frames,
                    sha256: chunk.mark.as_ref().and_then(full_mark_sha256),
                });
                kept.push(chunk);
            }
        }
        journal.chunks = kept;
        if track_has_audio {
            tracks_present.push(role);
        }
    }

    if !any_missing_open {
        return Err(Error::Service {
            code: "journal_not_missing_open_chunk",
            message: "No created open recording chunk is missing; run normal recovery instead."
                .into(),
        });
    }

    let last_ns = manifest.last_host_ns();
    for pause in &mut manifest.pauses {
        if pause.to_ns.is_none() {
            pause.to_ns = Some(last_ns.max(pause.from_ns));
        }
    }
    for pause in &mut manifest.track_pauses {
        pause.to_ns.get_or_insert(last_ns.max(pause.from_ns));
    }
    manifest.state = SessionState::Stopped;
    let end_ns = *manifest.stopped_ns.get_or_insert(last_ns);
    if manifest.stop_reason.is_none() {
        manifest.stop_reason = Some("recovered_partial".into());
    }
    manifest.stopped_at = Some(manifest.host_wall_time(end_ns).unwrap_or_else(Utc::now));

    let timeline = crate::timeline::Timeline::plan(
        dir,
        &manifest,
        &crate::timeline::TimelineOptions::default(),
    )?;
    if timeline.frames == 0 {
        return Err(Error::Service {
            code: "no_recoverable_audio",
            message: "No recoverable audio remains in this recording. You can discard it.".into(),
        });
    }

    let preview_token = broscribe_core::confirmation::digest(&PartialTokenPayload {
        session_id: &manifest.session_id,
        canonical_library,
        dir_identity,
        manifest_evidence,
        wal_evidence,
        checkpoint_evidence,
        missing_chunks: &missing_chunks,
        remaining_chunks: &remaining_chunks,
    })?;

    let preview = PartialRescuePreview {
        session_id: manifest.session_id.clone(),
        preview_token,
        missing_chunks,
        recoverable_frames: timeline.frames,
        recoverable_duration_s: timeline.duration_s(),
        tracks_present,
    };
    Ok(PartialRescueRecovered {
        manifest,
        preview,
        chunks: recovered_chunks,
    })
}

/// Removes the `session.wal` this writer created at `path`, only while the
/// path still names that exact file identity. Drops `created` before unlinking
/// so Windows permits removal.
fn remove_owned_wal(path: &Path, created: File) {
    let ours = broscribe_core::cleanup::file_identity(&created).ok();
    drop(created);
    let now = File::open(path)
        .ok()
        .filter(|f| f.metadata().is_ok_and(|m| m.is_file()))
        .and_then(|f| broscribe_core::cleanup::file_identity(&f).ok());
    if ours.is_some() && ours == now {
        let _ = fs::remove_file(path);
    }
}

/// Removes the empty chunk file this writer created at `path`, only while
/// the path still names it.
fn remove_created(path: &Path, created: &File) {
    let ours = broscribe_core::cleanup::file_identity(created).ok();
    let now = File::open(path)
        .ok()
        .filter(|f| f.metadata().is_ok_and(|m| m.is_file() && m.len() == 0))
        .and_then(|f| broscribe_core::cleanup::file_identity(&f).ok());
    if ours.is_some() && ours == now {
        let _ = fs::remove_file(path);
    }
}

/// Deletes a session's journal without touching unlisted or unowned chunks.
/// Refuses while it is still recording.
pub fn remove(dir: &Path) -> Result<()> {
    let (manifest, wal_info) = load_manifest_with_wal(dir)?;
    if manifest.state == SessionState::Recording {
        return Err(Error::InvalidInput(format!(
            "recording session {} is still recording",
            manifest.session_id
        )));
    }
    let Some(store) = broscribe_core::cleanup::StoreRoot::open(dir)? else {
        return Ok(());
    };
    let mut kept_any = false;
    for track in Track::ALL {
        for chunk in &manifest.track(track).chunks {
            let path = chunk_path(dir, track, chunk.seq);
            // Only an owned chunk whose mark still matches is removed.
            let removed = verify_chunk(&store, &path, chunk, true);
            if !removed && broscribe_core::cleanup::present_or_unknown(&path) {
                kept_any = true;
            }
        }
        let track_dir = dir.join(track.as_str());
        if !kept_any && let Some(mark) = &manifest.track(track).checkpoint_mark {
            let _ = store.remove_file(
                &track_dir.join(broscribe_core::cleanup::OPEN_CHUNK_PROOF),
                mark,
            );
        }
        match fs::remove_dir(&track_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => kept_any = true,
            Err(e) => return Err(Error::io_at(&track_dir, e)),
        }
    }
    if kept_any {
        return Ok(());
    }
    if let Some((mark, _)) = wal_info {
        let _ = store.remove_file(&dir.join(WAL_FILE), &mark);
    }
    clean_orphaned_visual_proof(&store, dir, true)?;
    for name in broscribe_core::cleanup::CAPTURE_METADATA
        .into_iter()
        .filter(|name| *name != MANIFEST_FILE)
    {
        let path = dir.join(name);
        if broscribe_core::cleanup::present_or_unknown(&path)
            && !remove_owned_metadata(&store, dir, name, true)?
        {
            tracing::warn!(path = %path.display(), "retaining unverified recording metadata");
        }
    }
    if broscribe_core::cleanup::entries(dir)?.len() != 1 {
        return Ok(());
    }
    store.remove_regular_file(&dir.join(MANIFEST_FILE))?;
    match fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(Error::io_at(dir, e)),
    }
}

/// Checks journal files for uninstall, which holds offline admission when applying.
pub fn clean_offline_files(dir: &Path, discard_unsaved: bool, apply: bool) -> Result<Vec<PathBuf>> {
    let mut verified = Vec::new();
    let Some(store) = broscribe_core::cleanup::StoreRoot::open(dir)? else {
        return Ok(verified);
    };
    if !broscribe_core::cleanup::regular_file(&dir.join(MANIFEST_FILE))? {
        return Ok(verified);
    }
    let Ok((manifest, wal_info)) = load_manifest_with_wal(dir) else {
        return Ok(verified);
    };
    if dir.file_name().and_then(|name| name.to_str()) != Some(&manifest.session_id) {
        return Ok(verified);
    }
    let mut chunks_left = false;
    for track in Track::ALL {
        for chunk in &manifest.track(track).chunks {
            let path = chunk_path(dir, track, chunk.seq);
            if discard_unsaved && verify_chunk(&store, &path, chunk, apply) {
                verified.push(path);
            } else if broscribe_core::cleanup::present_or_unknown(&path) {
                chunks_left = true;
            }
        }
        let proof = dir
            .join(track.as_str())
            .join(broscribe_core::cleanup::OPEN_CHUNK_PROOF);
        if let Some(mark) = &manifest.track(track).checkpoint_mark
            && store
                .verify_or_remove_file(&proof, mark, None, apply)
                .unwrap_or(false)
        {
            verified.push(proof);
        }
    }
    if discard_unsaved
        && let Some((mark, _)) = wal_info
        && store
            .verify_or_remove_file(&dir.join(WAL_FILE), &mark, None, apply)
            .unwrap_or(false)
    {
        verified.push(dir.join(WAL_FILE));
    }
    verified.extend(clean_orphaned_visual_proof(&store, dir, apply)?);
    for name in broscribe_core::cleanup::CAPTURE_METADATA
        .into_iter()
        .filter(|name| *name != MANIFEST_FILE)
    {
        let is_saved = name == broscribe_core::lifecycle::SAVED_JOURNAL;
        // The saved marker keeps audio still in the journal out of recovery.
        if is_saved && chunks_left && !discard_unsaved {
            continue;
        }
        let path = dir.join(name);
        if remove_owned_metadata(&store, dir, name, apply)? {
            let proof = broscribe_core::cleanup::journal_proof_path(&path);
            verified.extend([path, proof]);
            if is_saved && apply && !chunks_left {
                let _ = store.remove_regular_file(&dir.join(MANIFEST_FILE));
            }
        }
    }
    Ok(verified)
}

/// Retry before the saved marker can retire the manifest. A preview must
/// report only the remaining proof, never the already-removed text.
fn clean_orphaned_visual_proof(
    store: &broscribe_core::cleanup::StoreRoot,
    dir: &Path,
    apply: bool,
) -> Result<Option<PathBuf>> {
    use broscribe_core::cleanup::{VISUAL_CONTEXT, journal_proof_path, orphaned_visual_proof};
    let Some(expected) = orphaned_visual_proof(dir) else {
        return Ok(None);
    };
    let proof = journal_proof_path(&dir.join(VISUAL_CONTEXT));
    if apply {
        broscribe_core::fsutil::sync_dir(dir)?;
    }
    Ok(store
        .verify_or_remove_file(&proof, &expected, None, apply)?
        .then_some(proof))
}

/// Removes (or with `apply` false, only verifies) metadata file `name` and
/// its proof when [`broscribe_core::lifecycle::journal_removal_mark`] proves it
/// this capture's; anything else stays. Whether both were (or would be) removed.
fn remove_owned_metadata(
    store: &broscribe_core::cleanup::StoreRoot,
    dir: &Path,
    name: &str,
    apply: bool,
) -> Result<bool> {
    let Ok(Some(mark)) = broscribe_core::lifecycle::journal_removal_mark(dir, name) else {
        return Ok(false);
    };
    let path = dir.join(name);
    let proof = broscribe_core::cleanup::journal_proof_path(&path);
    let expected = broscribe_core::cleanup::journal_proof_mark(&proof, &mark)?;
    if !store
        .verify_or_remove_file(&path, &mark, None, apply)
        .unwrap_or(false)
    {
        return Ok(false);
    }
    if apply && name == broscribe_core::cleanup::VISUAL_CONTEXT {
        broscribe_core::fsutil::sync_dir(dir)?;
        return store.verify_or_remove_file(&proof, &expected, None, true);
    }
    Ok(store
        .verify_or_remove_file(&proof, &expected, None, apply)
        .unwrap_or(false))
}

fn verify_chunk(
    store: &broscribe_core::cleanup::StoreRoot,
    path: &Path,
    chunk: &ChunkEntry,
    apply: bool,
) -> bool {
    let Some((mark, identity)) = chunk.mark.as_ref().zip(
        chunk
            .file_id
            .as_deref()
            .and_then(broscribe_core::cleanup::FileIdentity::from_journal),
    ) else {
        return false;
    };
    chunk.owned
        && store
            .verify_or_remove_file(path, mark, Some(identity), apply)
            .unwrap_or(false)
}

/// Closed chunks per track whose samples [`JournalWriter::take_closed_audio`]
/// can still hand out; older ones are read back from their files.
pub const KEPT_CLOSED_CHUNKS: usize = 4;

/// Disk work a [`JournalWriter`] did, counted where it happens (successful
/// operations only). Each manifest write is a temp-file write, its fsync, a
/// rename and a directory fsync.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JournalStats {
    /// `session.json` rewrites.
    pub manifest_writes: u64,
    /// Bytes of those rewrites, summed.
    pub manifest_bytes: u64,
    /// Chunk files fsynced at close.
    pub chunk_fsyncs: u64,
    /// Audio bytes written to chunk files.
    pub audio_bytes: u64,
    /// Closed chunks whose samples [`JournalWriter::take_closed_audio`]
    /// handed out instead of a read back from disk.
    pub kept_chunks_taken: u64,
}

struct OpenChunk {
    path: PathBuf,
    file: File,
    /// Raw content SHA-256 for the 48-byte `.open-chunk.mark` prefix proof.
    hasher: Sha256,
    /// Full-file mark SHA-256 pre-seeded with `(max_frames * 4).to_le_bytes()`,
    /// matching [`full_handle_mark`] bit-for-bit on full chunks without a
    /// redundant read-back pass at close.
    full_hasher: Sha256,
    seq: u64,
    frames: u64,
    max_frames: u64,
    checkpoint_frames: u64,
    checkpoint_interval_frames: u64,
}

/// Single-threaded journal writer; the recorder runs it on its own thread.
pub struct JournalWriter {
    dir: PathBuf,
    manifest: SessionManifest,
    /// SHA-256 hex of the exact bytes last published to `session.json`.
    manifest_sha256: String,
    /// Open append-only `session.wal` for steady-state chunk turnover.
    wal_file: Option<File>,
    /// Owned `session.wal` retained after an uncertain write/sync or post-rename
    /// directory sync error until a subsequent durable `save_tracked` completes.
    stale_wal: Option<File>,
    /// Latest authenticated chain SHA-256 written to `wal_file`.
    wal_chain: Option<String>,
    wal_entries: usize,
    pending_wal_ops: Vec<WalRecord>,
    /// Empty chunks dropped from the in-memory manifest whose on-disk files
    /// may only be unlinked AFTER the manifest or WAL durably persists their
    /// removal (never leaving a published `file_id` pointing at a missing file).
    pending_empty_removals: Vec<(PathBuf, File)>,
    wal_line_buf: Vec<u8>,
    open: [Option<OpenChunk>; 2],
    proofs: [Option<File>; 2],
    next_seq: [u64; 2],
    /// The next chunk opened does not continue the previous one.
    next_after_gap: [bool; 2],
    /// Expected host time of the next block, unset at segment start.
    expected_ns: [Option<u64>; 2],
    paused: bool,
    #[cfg(not(target_endian = "little"))]
    bytes: Vec<u8>,
    manifest_buf: Vec<u8>,
    /// Since when `session.json` lacks a chunk close; `None` when it holds
    /// every close in [`Self::manifest`].
    unwritten_since: Option<Instant>,
    /// How long a chunk close may wait for the next manifest write.
    close_delay: Duration,
    /// Keep each open chunk's samples ([`Self::keep_closed_audio`]).
    keep_audio: bool,
    open_audio: [Vec<f32>; 2],
    /// `(seq, samples)` of recently closed chunks, oldest first.
    closed_audio: [VecDeque<(u64, Vec<f32>)>; 2],
    stats: JournalStats,
}

impl JournalWriter {
    /// Creates `<root>/<session_id>` (which must not exist) and its manifest.
    pub fn create(
        root: &Path,
        session_id: &str,
        meta: SessionMeta,
        chunk_seconds: f64,
        owner_pid: u32,
    ) -> Result<Self> {
        Self::create_with_started_at(root, session_id, meta, chunk_seconds, owner_pid, Utc::now())
    }

    /// Creates `<root>/<session_id>` with an explicit `started_at` timestamp
    /// in the initial manifest write (avoiding an immediate rewrite + fsync).
    pub fn create_with_started_at(
        root: &Path,
        session_id: &str,
        meta: SessionMeta,
        chunk_seconds: f64,
        owner_pid: u32,
        started_at: DateTime<Utc>,
    ) -> Result<Self> {
        if !(chunk_seconds > 0.0 && chunk_seconds <= 60.0) {
            return Err(Error::InvalidInput(format!(
                "chunk length {chunk_seconds} s is out of range"
            )));
        }
        let dir = session_dir(root, session_id)?;
        // A person may have linked the journal folder to a larger disk, and
        // refusing that would stop the recording: its target is made private.
        let target = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        broscribe_core::fsutil::create_private_dirs(&target).map_err(|e| Error::io_at(root, e))?;
        match private_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(Error::AlreadyExists(format!(
                    "recording journal {}",
                    dir.display()
                )));
            }
            Err(e) => return Err(Error::io_at(&dir, e)),
        }
        for track in Track::ALL {
            let sub = dir.join(track.as_str());
            private_dir(&sub).map_err(|e| Error::io_at(&sub, e))?;
        }
        let manifest = SessionManifest {
            version: MANIFEST_VERSION,
            session_id: session_id.to_string(),
            state: SessionState::Recording,
            owner_pid,
            started_at,
            stopped_at: None,
            stopped_ns: None,
            stop_reason: None,
            chunk_seconds,
            meta,
            mic: TrackJournal::default(),
            system: TrackJournal::default(),
            pauses: Vec::new(),
            track_pauses: Vec::new(),
            languages: Vec::new(),
            bookmarks: Vec::new(),
            notes: Vec::new(),
            participants: Vec::new(),
        };
        let (manifest_bytes, manifest_sha256) = write_manifest_bytes(&dir, &manifest)?;
        Ok(Self {
            dir,
            manifest,
            manifest_sha256,
            wal_file: None,
            stale_wal: None,
            wal_chain: None,
            wal_entries: 0,
            pending_wal_ops: Vec::new(),
            pending_empty_removals: Vec::new(),
            wal_line_buf: Vec::new(),
            open: [None, None],
            proofs: [None, None],
            next_seq: [0, 0],
            next_after_gap: [false, false],
            expected_ns: [None, None],
            paused: false,
            #[cfg(not(target_endian = "little"))]
            bytes: Vec::new(),
            manifest_buf: Vec::new(),
            unwritten_since: None,
            close_delay: Duration::ZERO,
            keep_audio: false,
            open_audio: [Vec::new(), Vec::new()],
            closed_audio: [VecDeque::new(), VecDeque::new()],
            stats: JournalStats {
                manifest_writes: 1,
                manifest_bytes,
                ..JournalStats::default()
            },
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Ledger or writer startup failed before any capture could open. Avoid
    /// a second manifest write (the disk may be full) and remove only our
    /// unchanged initial manifest and empty directories.
    pub(crate) fn remove_unstarted(self) -> Result<()> {
        let root = self.dir.parent().expect("journal below its root");
        let Some(store) = broscribe_core::cleanup::StoreRoot::open(root)? else {
            return Ok(());
        };
        let bytes = serde_json::to_vec(&self.manifest)
            .map_err(|e| Error::Internal(format!("serializing new recording journal: {e}")))?;
        if store.remove_file(&self.dir.join(MANIFEST_FILE), &full_bytes_mark(&bytes))? {
            for track in Track::ALL {
                let _ = fs::remove_dir(self.dir.join(track.as_str()));
            }
            let _ = fs::remove_dir(&self.dir);
        }
        Ok(())
    }

    pub fn manifest(&self) -> &SessionManifest {
        &self.manifest
    }

    /// What this writer has done to disk so far.
    pub fn stats(&self) -> JournalStats {
        self.stats
    }

    /// Lets the frame count of a chunk closed by [`Self::append`] wait up to
    /// `delay` for the next manifest write (normally the next chunk's
    /// opening, milliseconds later) instead of rewriting the manifest for it
    /// alone; [`Self::flush_due`] writes it once the delay is over. The chunk
    /// file is fsynced at close either way, so a crash meanwhile loses
    /// nothing: [`recover`] sizes the chunk from its file. Closes by
    /// rotation, pause, segment change and finish are always written at once.
    pub fn defer_close_writes(&mut self, delay: Duration) {
        self.close_delay = delay;
    }

    /// Writes a deferred chunk close whose delay is over.
    pub fn flush_due(&mut self) -> Result<()> {
        match self.unwritten_since {
            Some(since) if since.elapsed() >= self.close_delay => self.save(),
            _ => Ok(()),
        }
    }

    /// Keeps each chunk's samples in memory while it is open, so the audio of
    /// a chunk just closed can be taken with [`Self::take_closed_audio`]
    /// instead of read back from the file that was just fsynced.
    pub fn keep_closed_audio(&mut self) {
        self.keep_audio = true;
    }

    /// The samples of closed chunk `seq` of `track` (exactly what its file
    /// holds), if they are still kept; kept chunks before it are dropped.
    pub fn take_closed_audio(&mut self, track: Track, seq: u64) -> Option<Vec<f32>> {
        let kept = &mut self.closed_audio[track.index()];
        while kept.front().is_some_and(|(s, _)| *s < seq) {
            kept.pop_front();
        }
        if kept.front().is_some_and(|(s, _)| *s == seq) {
            self.stats.kept_chunks_taken += 1;
            kept.pop_front().map(|(_, samples)| samples)
        } else {
            None
        }
    }

    /// Uses the daemon's session start time rather than thread startup time.
    pub fn set_started_at(&mut self, started_at: DateTime<Utc>) -> Result<()> {
        self.manifest.started_at = started_at;
        self.save()
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// Writes the manifest with every pending change.
    fn save(&mut self) -> Result<()> {
        self.save_tracked(&mut false)
    }

    fn save_tracked(&mut self, published: &mut bool) -> Result<()> {
        let path = self.dir.join(MANIFEST_FILE);
        self.manifest_buf.clear();
        serde_json::to_writer(&mut self.manifest_buf, &self.manifest)
            .map_err(|e| Error::Internal(format!("serializing {}: {e}", path.display())))?;
        let next_sha256 = broscribe_core::schema::sha256_hex(&self.manifest_buf);
        let result =
            broscribe_core::fsutil::write_atomic_tracked(&path, &self.manifest_buf, published);
        if result.is_ok() {
            self.manifest_sha256 = next_sha256;
            self.pending_wal_ops.clear();
            for (empty_path, empty_file) in self.pending_empty_removals.drain(..) {
                remove_created(&empty_path, &empty_file);
            }
            self.wal_entries = 0;
            self.wal_chain = None;
            let wal_path = self.dir.join(WAL_FILE);
            if let Some(wal) = self.wal_file.take() {
                remove_owned_wal(&wal_path, wal);
            }
            if let Some(wal) = self.stale_wal.take() {
                remove_owned_wal(&wal_path, wal);
            }
        } else if *published {
            // The rename published `next_sha256` to live readers, but directory
            // sync failed. Retain the WAL file on disk until a subsequent full
            // `save_tracked` succeeds durably, and prevent WAL-only appends in
            // the meantime.
            self.manifest_sha256 = next_sha256;
            self.wal_chain = None;
            self.wal_entries = WAL_COMPACT_INTERVAL;
            if let Some(wal) = self.wal_file.take() {
                self.stale_wal = Some(wal);
            }
        }
        result?;
        let bytes = self.manifest_buf.len() as u64;
        self.unwritten_since = None;
        self.stats.manifest_writes += 1;
        self.stats.manifest_bytes += bytes;
        Ok(())
    }

    /// Appends pending chunk closes plus `open_record` to `session.wal` with
    /// `sync_file_data`, avoiding an O(N) `session.json` rewrite + temp-file +
    /// directory sync on every 5-second chunk turnover. Falls back cleanly to a
    /// full [`Self::save`] if an unexpected pre-existing `session.wal` is found.
    fn append_wal_tracked(&mut self, open_record: &WalRecord, published: &mut bool) -> Result<()> {
        let wal_path = self.dir.join(WAL_FILE);
        let mut created_now = false;
        if self.wal_file.is_none() {
            match OpenOptions::new()
                .create_new(true)
                .append(true)
                .open(&wal_path)
            {
                Ok(file) => {
                    self.wal_file = Some(file);
                    self.wal_chain = None;
                    created_now = true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    return self.save_tracked(published);
                }
                Err(e) => return Err(Error::io_at(&wal_path, e)),
            }
        }
        let mut next_chain = self.wal_chain.clone();
        self.manifest_buf.clear();
        if created_now {
            let header = WalRecord::Header {
                session_id: self.manifest.session_id.clone(),
                base_sha256: self.manifest_sha256.clone(),
            };
            append_chained_wal_line(
                &mut self.manifest_buf,
                &mut self.wal_line_buf,
                &mut next_chain,
                &header,
                &wal_path,
            )?;
        }
        for op in &self.pending_wal_ops {
            append_chained_wal_line(
                &mut self.manifest_buf,
                &mut self.wal_line_buf,
                &mut next_chain,
                op,
                &wal_path,
            )?;
        }
        append_chained_wal_line(
            &mut self.manifest_buf,
            &mut self.wal_line_buf,
            &mut next_chain,
            open_record,
            &wal_path,
        )?;

        let write_res = {
            let wal = self.wal_file.as_mut().expect("wal open");
            wal.write_all(&self.manifest_buf)
                .and_then(|()| broscribe_core::fsutil::sync_file_data(wal))
                .map_err(|e| Error::io_at(&wal_path, e))
                .and_then(|()| {
                    if created_now {
                        broscribe_core::fsutil::sync_dir(&self.dir)
                    } else {
                        Ok(())
                    }
                })
        };
        if let Err(err) = write_res {
            if created_now {
                if let Some(wal) = self.wal_file.take() {
                    remove_owned_wal(&wal_path, wal);
                }
                if wal_path.exists() {
                    *published = true;
                }
            } else {
                // Keep the owned handle so the next durable compaction unlinks
                // it cleanly instead of stranding an orphaned `session.wal`.
                // Because bytes may have reached the retained WAL, the open
                // chunk entry may already be visible to crash recovery.
                *published = true;
                if let Some(wal) = self.wal_file.take() {
                    self.stale_wal = Some(wal);
                }
                self.wal_chain = None;
                self.wal_entries = WAL_COMPACT_INTERVAL;
            }
            return Err(err);
        }
        *published = true;
        self.wal_chain = next_chain;
        self.pending_wal_ops.clear();
        for (empty_path, empty_file) in self.pending_empty_removals.drain(..) {
            remove_created(&empty_path, &empty_file);
        }
        self.unwritten_since = None;
        self.wal_entries += 1;
        self.stats.manifest_writes += 1;
        self.stats.manifest_bytes += self.manifest_buf.len() as u64;
        Ok(())
    }

    fn write_open_checkpoint(&mut self, track: Track) -> Result<()> {
        let t = track.index();
        let open = self.open[t].as_mut().expect("checkpoint after chunk write");
        let mut proof = [0u8; 48];
        proof[..8].copy_from_slice(&open.seq.to_le_bytes());
        proof[8..16].copy_from_slice(&(open.frames * 4).to_le_bytes());
        proof[16..].copy_from_slice(&open.hasher.clone().finalize());
        let checkpoint = self.proofs[t]
            .as_mut()
            .expect("open chunk has a checkpoint");
        checkpoint
            .rewind()
            .and_then(|()| checkpoint.write_all(&proof))
            .map_err(|e| Error::io_at(&open.path, e))?;
        open.checkpoint_frames = open.frames;
        self.manifest.track_mut(track).checkpoint_mark = Some(bytes_mark(&proof));
        Ok(())
    }

    /// Writes chunk closes no later write of this call carried, unless
    /// [`Self::defer_close_writes`] lets them wait.
    fn settle(&mut self) -> Result<()> {
        if self.unwritten_since.is_some() && self.close_delay.is_zero() {
            self.save()
        } else {
            Ok(())
        }
    }

    /// Starts a new segment (device or rate change) at `host_ns`.
    pub fn begin_segment(
        &mut self,
        track: Track,
        generation: u32,
        device: Option<String>,
        sample_rate: u32,
        host_ns: u64,
    ) -> Result<()> {
        self.begin_segment_with_device(track, generation, device, None, sample_rate, host_ns)
    }

    /// Starts a new segment with both device name and `device_id` in one
    /// manifest write (avoiding a follow-up `set_device` rewrite + fsync).
    pub fn begin_segment_with_device(
        &mut self,
        track: Track,
        generation: u32,
        device: Option<String>,
        device_id: Option<String>,
        sample_rate: u32,
        host_ns: u64,
    ) -> Result<()> {
        if sample_rate == 0 {
            return Err(Error::InvalidInput("segment sample rate is 0".into()));
        }
        self.close(track)?;
        let journal = self.manifest.track_mut(track);
        let index = journal.segments.len() as u32;
        journal.segments.push(Segment {
            index,
            generation,
            device,
            device_id,
            sample_rate,
            started_ns: host_ns,
        });
        let prev_after_gap = self.next_after_gap[track.index()];
        let prev_expected = self.expected_ns[track.index()];
        // A new segment is always a new run on the timeline.
        self.next_after_gap[track.index()] = false;
        self.expected_ns[track.index()] = None;
        if let Err(err) = self.write_or_restore(|m| {
            m.track_mut(track).segments.pop();
        }) {
            self.next_after_gap[track.index()] = prev_after_gap;
            self.expected_ns[track.index()] = prev_expected;
            return Err(err);
        }
        Ok(())
    }

    /// The current segment of `track`.
    pub fn segment(&self, track: Track) -> Option<&Segment> {
        self.manifest.track(track).segments.last()
    }

    /// Records which device capture `generation` of `track` opened: `id` is
    /// the device it asked for (`None`: the system default) and `name` its
    /// name when known. The capture may deliver audio, and so begin its
    /// segments, before the recorder learns this.
    pub fn set_device(
        &mut self,
        track: Track,
        generation: u32,
        name: Option<&str>,
        id: Option<&str>,
    ) -> Result<()> {
        let mut changed = false;
        for segment in &mut self.manifest.track_mut(track).segments {
            if segment.generation != generation {
                continue;
            }
            if let Some(name) = name
                && segment.device.as_deref() != Some(name)
            {
                segment.device = Some(name.to_string());
                changed = true;
            }
            if segment.device_id.as_deref() != id {
                segment.device_id = id.map(str::to_string);
                changed = true;
            }
        }
        if changed { self.save() } else { Ok(()) }
    }

    /// Appends samples captured from `host_start_ns` to the current segment
    /// of `track`. Dropped while paused. A block that starts more than
    /// [`GAP_NS`] after the open chunk's end starts a new chunk flagged
    /// `after_gap`. Returns whether the samples were journaled.
    pub fn append(&mut self, track: Track, host_start_ns: u64, samples: &[f32]) -> Result<bool> {
        if self.paused {
            return Ok(false);
        }
        self.append_unpaused(track, host_start_ns, samples)?;
        Ok(true)
    }

    /// The recorder has already excluded every paused interval by sample
    /// time. A delayed pre-pause callback remains valid while paused.
    pub(crate) fn append_unpaused(
        &mut self,
        track: Track,
        host_start_ns: u64,
        samples: &[f32],
    ) -> Result<()> {
        let Some(rate) = self.segment(track).map(|s| s.sample_rate) else {
            return Err(Error::Internal(format!(
                "{} audio before its first segment",
                track.as_str()
            )));
        };
        if samples.is_empty() {
            return Ok(());
        }
        let t = track.index();
        // A callback delivered after resume can still precede the pause.
        // Split on the first post-pause samples, even for sub-jitter pauses.
        let completed = &self.manifest.pauses[..self.manifest.pauses_before(host_start_ns)];
        let crossed_pause = completed
            .last()
            .and_then(|pause| pause.to_ns)
            .is_some_and(|end| {
                self.manifest
                    .track(track)
                    .chunks
                    .last()
                    .is_some_and(|chunk| chunk.host_start_ns < end)
            });
        if crossed_pause
            || self.expected_ns[t]
                .is_some_and(|expected| host_start_ns > expected.saturating_add(GAP_NS))
        {
            self.close(track)?;
            self.next_after_gap[t] = true;
        }
        let mut host = host_start_ns;
        let mut rest = samples;
        while !rest.is_empty() {
            if self.open[t].is_none() {
                // Its manifest write also carries the closes before it.
                self.open_chunk(track, host, rate)?;
            }
            let Some(open) = self.open[t].as_mut() else {
                return Err(Error::Internal("journal chunk did not open".into()));
            };
            let n = ((open.max_frames - open.frames) as usize).min(rest.len());
            let byte_len = n * 4;
            #[cfg(target_endian = "little")]
            let slice_bytes: &[u8] = {
                // SAFETY: `f32` has no padding, `u8` has alignment 1, and
                // `&rest[..n]` is initialized little-endian PCM bytes.
                unsafe { std::slice::from_raw_parts(rest.as_ptr().cast::<u8>(), byte_len) }
            };
            #[cfg(not(target_endian = "little"))]
            let slice_bytes: &[u8] = {
                self.bytes.resize(byte_len, 0);
                for (dst, &sample) in self.bytes.as_chunks_mut::<4>().0.iter_mut().zip(&rest[..n]) {
                    *dst = sample.to_le_bytes();
                }
                &self.bytes
            };
            open.file
                .write_all(slice_bytes)
                .map_err(|e| Error::io_at(&open.path, e))?;
            open.hasher.update(slice_bytes);
            open.full_hasher.update(slice_bytes);
            self.stats.audio_bytes += byte_len as u64;
            open.frames += n as u64;
            let need_checkpoint = open.checkpoint_frames == 0
                || open.frames.saturating_sub(open.checkpoint_frames)
                    >= open.checkpoint_interval_frames;
            let full = open.frames >= open.max_frames;
            if self.keep_audio {
                self.open_audio[t].extend_from_slice(&rest[..n]);
            }
            if need_checkpoint && (!full || open.checkpoint_frames == 0) {
                self.write_open_checkpoint(track)?;
            }
            host += frames_to_ns(n as u64, rate);
            rest = &rest[n..];
            if full {
                self.close(track)?;
            }
        }
        self.expected_ns[t] = Some(host);
        self.settle()
    }

    /// Frames lost before reaching the journal.
    pub fn add_dropped(&mut self, track: Track, frames: u64) {
        if frames == 0 {
            return;
        }
        self.manifest.track_mut(track).dropped_frames = self
            .manifest
            .track_mut(track)
            .dropped_frames
            .saturating_add(frames);
        self.pending_wal_ops
            .push(WalRecord::AddDropped { track, frames });
        self.next_after_gap[track.index()] = true;
    }

    fn open_chunk(&mut self, track: Track, host_start_ns: u64, rate: u32) -> Result<()> {
        let t = track.index();
        let seq = self.next_seq[t];
        let segment = self.segment(track).map_or(0, |s| s.index);
        let path = chunk_path(&self.dir, track, seq);
        let proof_path = path.with_file_name(broscribe_core::cleanup::OPEN_CHUNK_PROOF);
        if self.proofs[t].is_none() {
            self.proofs[t] = Some(
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&proof_path)
                    .map_err(|e| Error::io_at(&proof_path, e))?,
            );
        }
        // Created exclusively before it is listed as owned: an existing file
        // at the path is never adopted. Listed before any sample is written,
        // so recovery always knows the start of a chunk's audio.
        let file = OpenOptions::new()
            .read(true)
            // A failed mark may leave the cursor in the middle of the file.
            // Continuing capture must only ever append after previous samples.
            .append(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| Error::io_at(&path, e))?;
        let file_id = match broscribe_core::cleanup::file_identity(&file) {
            Ok(id) => id,
            Err(e) => {
                remove_created(&path, &file);
                return Err(Error::io_at(&path, e));
            }
        };
        if let Err(e) = broscribe_core::fsutil::sync_dir(path.parent().expect("track dir")) {
            remove_created(&path, &file);
            return Err(e);
        }
        let after_gap = std::mem::take(&mut self.next_after_gap[t]);
        let entry = ChunkEntry {
            seq,
            segment,
            host_start_ns,
            frames: None,
            after_gap,
            recovered: false,
            owned: true,
            file_id: Some(file_id),
            original_file_id: None,
            mark: None,
        };
        let wal_open = (seq > 0
            && self.wal_entries < WAL_COMPACT_INTERVAL
            && self.stale_wal.is_none())
        .then(|| WalRecord::OpenChunk {
            track,
            entry: entry.clone(),
        });
        self.manifest.track_mut(track).chunks.push(entry);
        let mut published = false;
        let persist = match &wal_open {
            Some(record) => self.append_wal_tracked(record, &mut published),
            None => self.save_tracked(&mut published),
        };
        let max_frames = ((self.manifest.chunk_seconds * f64::from(rate)).round() as u64).max(1);
        if let Err(e) = persist {
            self.manifest.track_mut(track).chunks.pop();
            self.next_after_gap[t] = after_gap;
            if published {
                // The manifest rename or WAL append may already have exposed
                // this open chunk's `file_id` to crash recovery. Never install
                // an unconfirmed chunk as writable (`self.open[t]` stays None);
                // advance `next_seq`, force compaction on the next write, and
                // retain the empty file on disk until a durable `save_tracked`
                // confirms it is no longer referenced before unlinking it.
                self.next_seq[t] = seq + 1;
                self.wal_entries = WAL_COMPACT_INTERVAL;
                self.pending_empty_removals.push((path, file));
            } else {
                remove_created(&path, &file);
            }
            return Err(e);
        }
        if self.keep_audio {
            self.open_audio[t] = Vec::with_capacity(max_frames as usize);
        }
        let mut full_hasher = Sha256::new();
        full_hasher.update((max_frames * 4).to_le_bytes());
        self.open[t] = Some(OpenChunk {
            path,
            file,
            hasher: Sha256::new(),
            full_hasher,
            seq,
            frames: 0,
            max_frames,
            checkpoint_frames: 0,
            checkpoint_interval_frames: u64::from(rate).max(1),
        });
        self.next_seq[t] = seq + 1;
        Ok(())
    }

    /// Fsyncs and closes the open chunk of `track`, if any, in memory; the
    /// caller's next manifest write records it. Returns whether one was
    /// closed.
    fn close(&mut self, track: Track) -> Result<bool> {
        let t = track.index();
        let Some(open) = self.open[t].as_mut() else {
            return Ok(false);
        };
        // A rejected pause can be retried. Keep the handle and preview until
        // sync and mark verification have all completed.
        broscribe_core::fsutil::sync_file_data(&open.file)
            .map_err(|e| Error::io_at(&open.path, e))?;
        self.stats.chunk_fsyncs += 1;
        let mark = if open.frames == 0 {
            None
        } else if open.frames == open.max_frames
            && open
                .file
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.len() == open.frames * 4)
        {
            Some(Mark::FullFile {
                len: open.frames * 4,
                sha256: broscribe_core::schema::hex(&open.full_hasher.clone().finalize()),
            })
        } else {
            Some(full_handle_mark(&open.path, &mut open.file)?)
        };
        let open = self.open[t].take().expect("chunk still open");
        let audio = std::mem::take(&mut self.open_audio[t]);
        let journal = self.manifest.track_mut(track);
        if open.frames == 0 {
            // Nothing was written: forget the chunk in the manifest, but defer
            // unlinking the empty file until the manifest or WAL durably
            // persists its removal so crash recovery never sees a published
            // `file_id` pointing at a missing file.
            journal.chunks.retain(|c| c.seq != open.seq);
            self.pending_empty_removals.push((open.path, open.file));
            self.pending_wal_ops.push(WalRecord::RemoveEmptyChunk {
                track,
                seq: open.seq,
            });
        } else {
            let checkpoint_mark = journal.checkpoint_mark.clone();
            if let Some(entry) = journal.chunks.iter_mut().rev().find(|c| c.seq == open.seq) {
                // The bytes this writer wrote, never whatever the path names now.
                entry.mark = mark.clone();
                entry.frames = Some(open.frames);
            }
            self.pending_wal_ops.push(WalRecord::CloseChunk {
                track,
                seq: open.seq,
                frames: open.frames,
                mark,
                checkpoint_mark,
            });
            if self.keep_audio {
                let kept = &mut self.closed_audio[t];
                kept.push_back((open.seq, audio));
                if kept.len() > KEPT_CLOSED_CHUNKS {
                    kept.pop_front();
                }
            }
        }
        self.unwritten_since.get_or_insert_with(Instant::now);
        Ok(open.frames > 0)
    }

    /// Closes every open chunk and writes the manifest, so the cutoff covers
    /// everything captured so far, on disk too; the next blocks continue in
    /// new chunks without a gap.
    pub fn rotate(&mut self) -> Result<Cutoff> {
        for track in Track::ALL {
            self.close(track)?;
        }
        if self.unwritten_since.is_some() {
            self.save()?;
        }
        Ok(self.manifest.durable_cutoff())
    }

    pub fn cutoff(&self) -> Cutoff {
        self.manifest.durable_cutoff()
    }

    /// Recording time of `host_ns` under the current pauses.
    pub fn recording_s(&self, host_ns: u64) -> f64 {
        recording_ns(&self.manifest.pauses, host_ns) as f64 / 1e9
    }

    pub(crate) fn track_down(&mut self, track: Track, from_ns: u64) -> Result<()> {
        self.manifest.track_pauses.push(TrackPauseSpan {
            track,
            from_ns,
            to_ns: None,
        });
        // The next input may start sending audio before its identity is
        // known. Suspend the previous calibration in the same durable write.
        let previous = (track == Track::Mic).then(|| self.manifest.meta.echo_handling.take());
        self.write_or_restore(|m| {
            m.track_pauses.pop();
            if let Some(previous) = previous {
                m.meta.echo_handling = previous;
            }
        })
    }

    pub(crate) fn track_resumed(&mut self, track: Track, to_ns: u64) -> Result<()> {
        let Some(index) = self
            .manifest
            .track_pauses
            .iter()
            .rposition(|span| span.track == track && span.to_ns.is_none())
        else {
            return Ok(());
        };
        let span = &mut self.manifest.track_pauses[index];
        span.to_ns = Some(to_ns.max(span.from_ns));
        self.write_or_restore(|m| m.track_pauses[index].to_ns = None)
    }

    fn close_for_pause(&mut self) -> Result<()> {
        for track in Track::ALL {
            self.close(track)?;
        }
        Ok(())
    }

    pub fn pause(&mut self, host_ns: u64) -> Result<()> {
        if self.paused {
            return Ok(());
        }
        self.close_for_pause()?;
        self.manifest.pauses.push(PauseSpan {
            from_ns: host_ns,
            to_ns: None,
        });
        self.write_or_restore(|m| {
            m.pauses.pop();
        })?;
        self.paused = true;
        Ok(())
    }

    pub fn resume(&mut self, host_ns: u64) -> Result<()> {
        if !self.paused {
            return Ok(());
        }
        // Late pre-pause audio may have reopened a chunk.
        self.close_for_pause()?;
        if let Some(span) = self.manifest.pauses.last_mut() {
            span.to_ns = Some(host_ns.max(span.from_ns));
        }
        self.write_or_restore(|m| {
            if let Some(span) = m.pauses.last_mut() {
                span.to_ns = None;
            }
        })?;
        self.paused = false;
        Ok(())
    }

    pub fn set_language(&mut self, host_ns: u64, language: &str) -> Result<()> {
        self.manifest.languages.push(LanguageSpan {
            at_ns: host_ns,
            language: language.to_string(),
        });
        self.write_or_restore(|m| drop(m.languages.pop()))
    }

    pub fn bookmark(&mut self, host_ns: u64, label: Option<String>) -> Result<()> {
        self.manifest.bookmarks.push(Bookmark {
            at_ns: host_ns,
            label,
        });
        self.write_or_restore(|m| drop(m.bookmarks.pop()))
    }

    pub fn note(&mut self, host_ns: u64, text: &str) -> Result<()> {
        self.manifest.notes.push(Note {
            at_ns: host_ns,
            text: text.to_string(),
        });
        // A failed write keeps nothing: the caller's retry (or a later,
        // unrelated save, which rewrites the whole manifest) writes it once.
        self.write_or_restore(|m| drop(m.notes.pop()))
    }

    pub fn add_tag(&mut self, tag: &str) -> Result<()> {
        if self.manifest.meta.tags.iter().any(|t| t == tag) {
            return Ok(());
        }
        let before = self.manifest.meta.tags.clone();
        self.manifest.meta.tags.push(tag.to_string());
        self.write_or_restore(|m| m.meta.tags = before)
    }

    /// Removes `tag`, compared trimmed and case-insensitively.
    pub fn remove_tag(&mut self, tag: &str) -> Result<()> {
        let fold = |t: &str| t.trim().to_lowercase();
        let tag = fold(tag);
        let before = self.manifest.meta.tags.clone();
        self.manifest.meta.tags.retain(|t| fold(t) != tag);
        if self.manifest.meta.tags.len() == before.len() {
            return Ok(());
        }
        self.write_or_restore(|m| m.meta.tags = before)
    }

    pub fn mark_meeting_app_seen(&mut self) -> Result<()> {
        if self.manifest.meta.meeting_app_seen {
            return Ok(());
        }
        self.manifest.meta.meeting_app_seen = true;
        self.write_or_restore(|m| m.meta.meeting_app_seen = false)
    }

    /// Replaces the current explicit decision without duplicating the person.
    /// A failed write leaves the decision unrecorded, in memory too, so no
    /// later write can persist an attendance reported as not recorded.
    pub fn set_participant(&mut self, person_ref: &str, name: &str, confirm: bool) -> Result<()> {
        if person_ref.is_empty() {
            return Err(Error::InvalidInput("participant reference is empty".into()));
        }
        let before = self.manifest.participants.clone();
        if let Some(participant) = self
            .manifest
            .participants
            .iter_mut()
            .find(|p| p.person_ref == person_ref)
        {
            participant.name = confirm.then(|| name.to_owned());
            participant.removed = !confirm;
            participant.evidence = vec!["user".into()];
        } else {
            self.manifest.participants.push(Participant {
                person_ref: person_ref.into(),
                name: confirm.then(|| name.to_owned()),
                evidence: vec!["user".into()],
                removed: !confirm,
            });
        }
        self.write_or_restore(|m| m.participants = before)
    }

    /// An unsuccessful command leaves the previous state in effect.
    fn write_or_restore(&mut self, restore: impl FnOnce(&mut SessionManifest)) -> Result<()> {
        let mut published = false;
        let written = self.save_tracked(&mut published);
        if written.is_err() {
            restore(&mut self.manifest);
            // A directory sync error can leave the rejected edit visible
            // to crash recovery. Republish the restored state once, keeping
            // any chunks closed by the operation and the original error.
            if published && let Err(error) = self.save() {
                tracing::warn!(
                    code = error.code(),
                    "could not confirm recording journal rollback"
                );
            }
        }
        written
    }

    pub fn set_meta(&mut self, mut meta: SessionMeta) -> Result<()> {
        meta.library_root
            .clone_from(&self.manifest.meta.library_root);
        self.manifest.meta = meta;
        self.save()
    }

    /// Closes the journal: fsyncs open chunks, ends an open pause and marks
    /// the session `stopped`.
    pub fn finish(self, host_ns: u64, reason: &str) -> Result<SessionManifest> {
        self.finish_with(host_ns, reason, |_| {})
    }

    pub(crate) fn finish_with(
        mut self,
        host_ns: u64,
        reason: &str,
        closed: impl FnOnce(&mut Self),
    ) -> Result<SessionManifest> {
        for track in Track::ALL {
            self.close(track)?;
        }
        // An earlier close can fail after consuming the open file handle.
        // Leave that chunk recoverable instead of saving it as stopped.
        if Track::ALL.iter().any(|&track| {
            self.manifest
                .track(track)
                .chunks
                .iter()
                .any(|c| c.frames.is_none())
        }) {
            return Err(Error::Internal(
                "a journal chunk could not be closed".into(),
            ));
        }
        if let Some(span) = self.manifest.pauses.last_mut()
            && span.to_ns.is_none()
        {
            span.to_ns = Some(host_ns.max(span.from_ns));
        }
        self.manifest.state = SessionState::Stopped;
        for pause in &mut self.manifest.track_pauses {
            pause.to_ns.get_or_insert(host_ns.max(pause.from_ns));
        }
        self.manifest.stopped_at = Some(Utc::now());
        self.manifest.stopped_ns = Some(host_ns);
        self.manifest.stop_reason = Some(reason.to_string());
        self.save()?;
        closed(&mut self);
        Ok(self.manifest)
    }
}

/// Reads one chunk's samples (at most its listed frame count), verifying
/// marked chunks by content so a genuine backup restore still reads.
pub fn read_chunk(dir: &Path, track: Track, chunk: &ChunkEntry) -> Result<Vec<f32>> {
    let mut bytes = Vec::new();
    let mut samples = Vec::new();
    read_chunk_into(dir, track, chunk, &mut bytes, &mut samples)?;
    Ok(samples)
}

/// [`read_chunk`], reusing caller-supplied byte and sample buffers across
/// consecutive chunks to avoid multi-gigabyte per-chunk allocation churn
/// during timeline finalization.
pub fn read_chunk_into(
    dir: &Path,
    track: Track,
    chunk: &ChunkEntry,
    bytes: &mut Vec<u8>,
    samples: &mut Vec<f32>,
) -> Result<()> {
    let path = chunk_path(dir, track, chunk.seq);
    if chunk.mark.is_some() && !broscribe_core::cleanup::regular_file(&path)? {
        return Err(Error::InvalidInput(format!(
            "{} is not a regular recording chunk",
            path.display()
        )));
    }
    // A replaced file may have any size: read no more than the chunk lists
    // (one byte past its mark, so a longer file still fails the mark).
    let limit = match &chunk.mark {
        Some(Mark::File { len, .. } | Mark::FullFile { len, .. }) => len.saturating_add(1),
        _ => chunk.frames.map_or(u64::MAX, |n| n.saturating_mul(4)),
    };
    bytes.clear();
    let file = File::open(&path).map_err(|e| Error::io_at(&path, e))?;
    if let Ok(meta) = file.metadata() {
        bytes.reserve(meta.len().min(limit) as usize);
    }
    file.take(limit)
        .read_to_end(bytes)
        .map_err(|e| Error::io_at(&path, e))?;
    if let Some(mark) = &chunk.mark
        && !mark.matches_bytes(bytes)
    {
        return Err(Error::InvalidInput(format!(
            "{} differs from the saved recording chunk",
            path.display()
        )));
    }
    let frames = chunk.frames.unwrap_or((bytes.len() / 4) as u64) as usize;
    samples.clear();
    samples.reserve(frames.min(bytes.len() / 4));
    samples.extend(
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .take(frames)
            .map(|b| f32::from_le_bytes(*b)),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r70_reads_only_verified_bytes_from_a_marked_chunk() {
        let root = tempfile::tempdir().unwrap();
        let mut w =
            JournalWriter::create(root.path(), "s1", SessionMeta::default(), 5.0, 0).unwrap();
        w.begin_segment(Track::Mic, 0, None, 192_000, 0).unwrap();
        w.append(Track::Mic, 0, &[0.25; 600_000]).unwrap();
        let dir = w.dir().to_owned();
        let manifest = w.finish(3_125_000_000, "user").unwrap();
        let mut chunk = manifest.mic.chunks[0].clone();
        let path = chunk_path(&dir, Track::Mic, chunk.seq);
        let mut bytes = fs::read(&path).unwrap();
        // This offset is outside both ends covered by a sampled mark.
        let offset = bytes.len() / 2;
        bytes[offset..offset + 4].copy_from_slice(&0.75f32.to_le_bytes());
        fs::write(&path, &bytes).unwrap();
        assert!(read_chunk(&dir, Track::Mic, &chunk).is_err());
        // A far larger (sparse) replacement is refused, or cut to the listed
        // frames in an older journal without marks, before it fills memory.
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(1 << 28).unwrap();
        let (mut read, mut samples) = (Vec::new(), Vec::new());
        assert!(read_chunk_into(&dir, Track::Mic, &chunk, &mut read, &mut samples).is_err());
        chunk.mark = None;
        read_chunk_into(&dir, Track::Mic, &chunk, &mut read, &mut samples).unwrap();
        assert_eq!((samples.len(), samples[offset / 4]), (600_000, 0.75));
        assert!(read.capacity() <= 2 * bytes.len(), "{}", read.capacity());
    }

    fn writer(root: &Path) -> JournalWriter {
        JournalWriter::create(root, "s1", SessionMeta::default(), 1.0, 42).unwrap()
    }

    fn ramp(n: usize, start: f32) -> Vec<f32> {
        (0..n).map(|i| start + i as f32).collect()
    }

    #[test]
    fn rejected_pause_preserves_open_chunk_and_preview_after_a_mark_failure() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.keep_closed_audio();
        let track = Track::Mic;
        w.begin_segment(track, 0, None, 100, 0).unwrap();
        w.append(track, 0, &[0.25; 5]).unwrap();
        let open = w.open[track.index()].as_mut().unwrap();
        let seq = open.seq;
        // A write-only handle allows sync but fails the verification read.
        let write_only = OpenOptions::new()
            .write(true)
            .open(chunk_path(&w.dir, track, seq))
            .unwrap();
        let mut original = std::mem::replace(&mut open.file, write_only);
        assert!(w.pause(50_000_000).is_err());
        assert!(!w.is_paused());
        original.rewind().unwrap();
        w.open[track.index()].as_mut().unwrap().file = original;
        w.append(track, 50_000_000, &[0.5; 2]).unwrap();
        w.pause(70_000_000).unwrap();
        let samples = w.take_closed_audio(track, seq).unwrap();
        assert_eq!(samples, [0.25, 0.25, 0.25, 0.25, 0.25, 0.5, 0.5]);
        let bytes: Vec<_> = samples.iter().flat_map(|x| x.to_le_bytes()).collect();
        assert_eq!(fs::read(chunk_path(&w.dir, track, seq)).unwrap(), bytes);
    }

    // Fail manifest writes before publication even under a privileged test runner.
    fn with_blocked_manifest(dir: &Path, run: impl FnOnce()) {
        let blocked = dir.with_file_name("blocked");
        fs::rename(dir, &blocked).unwrap();
        fs::write(dir, b"blocked").unwrap();
        run();
        fs::remove_file(dir).unwrap();
        fs::rename(&blocked, dir).unwrap();
    }

    #[test]
    fn failed_pause_and_resume_keep_capture_and_manifest_in_sync() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        let dir = w.dir().to_owned();
        for pausing in [true, false] {
            with_blocked_manifest(&dir, || {
                let result = if pausing { w.pause(1) } else { w.resume(6) };
                assert!(result.is_err());
            });
            assert_eq!(w.is_paused(), !pausing);
            // A directory sync can fail after the new manifest is already
            // visible. Check it before a later note can hide a disagreement.
            #[cfg(debug_assertions)]
            {
                let before = load_manifest(&dir).unwrap().pauses;
                broscribe_core::fsutil::fail_next_dir_sync_for(Some(MANIFEST_FILE));
                let result = if pausing { w.pause(1) } else { w.resume(6) };
                assert!(result.is_err());
                assert_eq!(w.is_paused(), !pausing);
                assert_eq!(w.manifest().pauses, before);
                assert_eq!(load_manifest(&dir).unwrap().pauses, before);
            }
            w.note(if pausing { 2 } else { 7 }, "Synthetic note")
                .unwrap();
            let pauses = load_manifest(&dir).unwrap().pauses;
            if pausing {
                assert!(pauses.is_empty());
                w.pause(5).unwrap();
            } else {
                assert_eq!(pauses.len(), 1);
                assert_eq!(pauses[0].to_ns, None);
                w.resume(9).unwrap();
            }
        }
        let pauses = load_manifest(&dir).unwrap().pauses;
        assert_eq!(pauses.len(), 1);
        assert_eq!((pauses[0].from_ns, pauses[0].to_ns), (5, Some(9)));
        assert!(!w.is_paused());
    }

    #[cfg(unix)]
    #[test]
    fn a_journal_folder_linked_to_another_disk_still_records_privately() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (disk, root) = (dir.path().join("disk"), dir.path().join("journal"));
        fs::create_dir(&disk).unwrap();
        fs::set_permissions(&disk, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&disk, &root).unwrap();
        assert!(writer(&root).dir().join(MANIFEST_FILE).is_file());
        let mode = || fs::metadata(&disk).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(), 0o700);

        // A folder its owner made read-only stays so.
        fs::set_permissions(&disk, fs::Permissions::from_mode(0o500)).unwrap();
        let _ = JournalWriter::create(&root, "s2", SessionMeta::default(), 1.0, 42);
        assert_eq!(mode(), 0o500);
        fs::set_permissions(&disk, fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// A manifest write that fails leaves no unwritten attendance or tag in
    /// memory for a later, successful write to persist.
    #[test]
    fn failed_metadata_writes_are_never_persisted_later() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        let dir = w.dir().to_owned();
        with_blocked_manifest(&dir, || {
            assert!(
                w.set_participant("p-0000aa", "Synthetic Example", true)
                    .is_err()
            );
            assert!(w.add_tag("unsaved").is_err());
            assert!(w.mark_meeting_app_seen().is_err());
            assert!(!w.manifest().meta.meeting_app_seen);
            assert!(w.manifest().participants.is_empty());
            assert!(w.manifest().meta.tags.is_empty());
        });
        // A later metadata write succeeds and carries only what was written.
        w.bookmark(0, None).unwrap();
        let on_disk = load_manifest(&dir).unwrap();
        assert!(on_disk.participants.is_empty());
        assert!(on_disk.meta.tags.is_empty());
        assert_eq!(on_disk.bookmarks.len(), 1);
        assert!(!on_disk.meta.meeting_app_seen);
        w.mark_meeting_app_seen().unwrap();
        assert!(load_manifest(&dir).unwrap().meta.meeting_app_seen);
    }

    /// R18A-5: a note, bookmark or language change whose write failed is
    /// not kept in memory, so neither its retry nor an unrelated later save
    /// writes a second copy.
    #[test]
    fn failed_note_writes_are_written_once_on_retry() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        let dir = w.dir().to_owned();
        let languages = w.manifest().languages.len();
        with_blocked_manifest(&dir, || {
            // Two failed attempts in a row keep nothing either.
            assert!(w.note(5, "Synthetic note").is_err());
            assert!(w.note(5, "Synthetic note").is_err());
            assert!(w.bookmark(6, Some("Synthetic mark".into())).is_err());
            assert!(w.set_language(7, "pt").is_err());
            assert!(w.manifest().notes.is_empty());
            assert!(w.manifest().bookmarks.is_empty());
            assert_eq!(w.manifest().languages.len(), languages);
        });
        // An unrelated save carries none of them.
        w.add_tag("synthetic").unwrap();
        let on_disk = load_manifest(&dir).unwrap();
        assert!(on_disk.notes.is_empty() && on_disk.bookmarks.is_empty());
        assert_eq!(on_disk.languages.len(), languages);
        // The retry writes exactly one of each.
        w.note(5, "Synthetic note").unwrap();
        w.bookmark(6, Some("Synthetic mark".into())).unwrap();
        w.set_language(7, "pt").unwrap();
        let on_disk = load_manifest(&dir).unwrap();
        assert_eq!(on_disk.notes.len(), 1);
        assert_eq!(on_disk.bookmarks.len(), 1);
        assert_eq!(on_disk.languages.len(), languages + 1);
    }

    #[test]
    fn chunks_roll_over_and_are_listed() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::Mic, 0, Some("Mic".into()), 100, 0)
            .unwrap();
        // 250 frames at 100 Hz with 1 s chunks: 100 + 100 + 50 (open).
        assert!(w.append(Track::Mic, 0, &ramp(250, 0.0)).unwrap());
        let m = w.manifest().clone();
        assert_eq!(m.mic.chunks.len(), 3);
        assert_eq!(m.mic.chunks[0].frames, Some(100));
        assert_eq!(m.mic.chunks[1].host_start_ns, 1_000_000_000);
        assert_eq!(m.mic.chunks[2].frames, None);
        assert_eq!(
            w.cutoff(),
            Cutoff {
                mic: Some(1),
                system: None
            }
        );
        let on_disk = load_manifest(w.dir()).unwrap();
        assert_eq!(on_disk.mic.chunks.len(), 3);

        let dir = w.dir().to_path_buf();
        let m = w.finish(2_500_000_000, "user").unwrap();
        assert_eq!(m.state, SessionState::Stopped);
        assert_eq!(m.mic.chunks[2].frames, Some(50));
        let samples: Vec<f32> = m
            .mic
            .chunks
            .iter()
            .flat_map(|c| read_chunk(&dir, Track::Mic, c).unwrap())
            .collect();
        assert_eq!(samples, ramp(250, 0.0));
    }

    #[test]
    fn late_block_starts_a_gap_chunk() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::System, 0, None, 100, 0).unwrap();
        w.append(Track::System, 0, &ramp(30, 0.0)).unwrap();
        // Jitter below the threshold continues the chunk.
        w.append(Track::System, 300_000_000 + 1_000_000, &ramp(10, 30.0))
            .unwrap();
        // 1 s later than expected: new chunk after a gap.
        w.append(Track::System, 2_000_000_000, &ramp(10, 40.0))
            .unwrap();
        let chunks = &w.manifest().system.chunks;
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].frames, Some(40));
        assert!(!chunks[0].after_gap);
        assert!(chunks[1].after_gap);
        assert_eq!(chunks[1].host_start_ns, 2_000_000_000);
    }

    #[test]
    fn a_dropped_callback_is_not_time_compressed() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::System, 0, None, 48_000, 0).unwrap();
        w.append(Track::System, 0, &[0.25; 960]).unwrap();
        // One missing 20 ms callback is a real timeline hole, not jitter.
        w.append(Track::System, 40_000_000, &[0.5; 960]).unwrap();
        let manifest = w.finish(60_000_000, "user").unwrap();
        let timeline = crate::timeline::Timeline::plan(
            &root.path().join("s1"),
            &manifest,
            &crate::timeline::TimelineOptions::default(),
        )
        .unwrap();
        let samples = timeline.read_track(Track::System).unwrap();
        assert_eq!(samples.len(), 2880);
        assert!(samples[..960].iter().all(|s| *s == 0.25));
        assert!(samples[960..1920].iter().all(|s| *s == 0.0));
        assert!(samples[1920..].iter().all(|s| *s == 0.5));
    }

    #[test]
    fn crash_recovery_sizes_truncated_chunk() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        w.append(Track::Mic, 0, &ramp(130, 0.0)).unwrap();
        w.pause(1_300_000_000).unwrap();
        w.resume(2_000_000_000).unwrap();
        w.append(Track::Mic, 2_000_000_000, &ramp(20, 130.0))
            .unwrap();
        w.track_down(Track::System, 2_100_000_000).unwrap();
        w.pause(2_200_000_000).unwrap();
        let dir = w.dir().to_path_buf();
        // Simulate a crash: the writer vanishes with chunk 2 open and the
        // last sample torn in half.
        let open_seq = w.manifest().mic.chunks.last().unwrap().seq;
        std::mem::forget(w);
        let path = chunk_path(&dir, Track::Mic, open_seq);
        let len = fs::metadata(&path).unwrap().len();
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(len - 2).unwrap();
        drop(file);
        let before = load_manifest(&dir).unwrap();
        // Chunk 2 was closed by the pause, so make it look open again.
        let mut crashed = before.clone();
        crashed.mic.chunks.last_mut().unwrap().frames = None;
        crashed.pauses.last_mut().unwrap().to_ns = None;
        // A chunk listed but never created is dropped by recovery.
        crashed.mic.chunks.push(ChunkEntry {
            seq: open_seq + 1,
            segment: 0,
            host_start_ns: 9_000_000_000,
            frames: None,
            after_gap: true,
            recovered: false,
            owned: true,
            file_id: None,
            original_file_id: None,
            mark: None,
        });
        write_manifest(&dir, &crashed).unwrap();

        let m = recover(&dir).unwrap();
        assert_eq!(m.state, SessionState::Stopped);
        assert_eq!(m.stop_reason.as_deref(), Some("recovered"));
        let last = m.mic.chunks.last().unwrap();
        assert_eq!(last.seq, open_seq);
        assert_eq!(last.frames, Some(19), "torn sample dropped");
        assert!(last.recovered);
        assert!(m.pauses.iter().all(|p| p.to_ns.is_some()));
        assert_eq!(
            m.track_pauses,
            [TrackPauseSpan {
                track: Track::System,
                from_ns: 2_100_000_000,
                to_ns: Some(2_190_000_000),
            }]
        );
        let samples: Vec<f32> = m
            .mic
            .chunks
            .iter()
            .flat_map(|c| read_chunk(&dir, Track::Mic, c).unwrap())
            .collect();
        assert_eq!(samples, ramp(149, 0.0));
        // The torn file has no matching checkpoint. Its frames are readable,
        // but even a stopped journal cannot delete the unverified bytes.
        assert_eq!(recover(&dir).unwrap(), m);
        remove(&dir).unwrap();
        assert_eq!(fs::metadata(path).unwrap().len(), len - 2);
    }

    #[test]
    fn time_map_removes_pauses() {
        let map = TimeMap {
            pauses: vec![
                PauseSpan {
                    from_ns: 10,
                    to_ns: Some(20),
                },
                PauseSpan {
                    from_ns: 30,
                    to_ns: None,
                },
            ],
        };
        assert_eq!(map.recording_ns(5), 5);
        assert_eq!(map.recording_ns(15), 10, "inside a pause: its start");
        assert_eq!(map.recording_ns(25), 15);
        assert_eq!(map.recording_ns(40), 20, "open pause runs to now");
    }

    #[test]
    fn rejects_bad_ids_and_existing_sessions() {
        let root = tempfile::tempdir().unwrap();
        assert!(session_dir(root.path(), "../x").is_err());
        assert!(session_dir(root.path(), "").is_err());
        let _w = writer(root.path());
        assert_eq!(
            JournalWriter::create(root.path(), "s1", SessionMeta::default(), 1.0, 1)
                .err()
                .unwrap()
                .code(),
            "already_exists"
        );
        assert_eq!(list_sessions(root.path()).unwrap().len(), 1);
        assert!(remove(&root.path().join("s1")).is_err(), "still recording");
    }

    /// One unreadable journal never hides another one's recovery; only an
    /// unreadable root fails the sweep.
    #[test]
    fn recovery_reports_a_corrupt_journal_and_recovers_the_rest() {
        let root = tempfile::tempdir().unwrap();
        let library = root.path().canonicalize().unwrap();
        let meta = SessionMeta {
            library_root: Some(library.clone()),
            ..Default::default()
        };
        let mut healthy = JournalWriter::create(root.path(), "healthy", meta, 1.0, 1).unwrap();
        healthy.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        healthy.append(Track::Mic, 0, &ramp(150, 0.0)).unwrap();
        let healthy_dir = healthy.dir().to_owned();
        std::mem::forget(healthy);
        let corrupt =
            JournalWriter::create(root.path(), "corrupt", SessionMeta::default(), 1.0, 1).unwrap();
        let corrupt_dir = corrupt.dir().to_owned();
        drop(corrupt);
        fs::write(corrupt_dir.join(MANIFEST_FILE), b"{\"version\":1,").unwrap();

        let recovery = recover_orphans(root.path(), &library).unwrap();
        assert_eq!(recovery.recovered.len(), 1);
        assert_eq!(recovery.recovered[0].dir, healthy_dir);
        let manifest = &recovery.recovered[0].manifest;
        assert_eq!(manifest.state, SessionState::Stopped);
        let frames: u64 = manifest.mic.chunks.iter().filter_map(|c| c.frames).sum();
        assert_eq!(frames, 150);
        assert_eq!(recovery.failed.len(), 1);
        assert_eq!(recovery.failed[0].dir, corrupt_dir);
        assert!(recovery.failed[0].corrupt());
        assert_eq!(
            fs::read(corrupt_dir.join(MANIFEST_FILE)).unwrap(),
            b"{\"version\":1,",
            "a failed journal is left as it was"
        );

        let not_a_dir = root.path().join("file");
        fs::write(&not_a_dir, b"").unwrap();
        assert!(recover_orphans(&not_a_dir, &library).is_err());
        assert!(
            recover_orphans(&root.path().join("absent"), &library)
                .unwrap()
                .recovered
                .is_empty()
        );
    }

    /// A chunk close waiting for the next manifest write loses nothing in a
    /// crash, and the kept samples are exactly the file's.
    #[test]
    fn deferred_close_survives_a_crash_with_identical_audio() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.defer_close_writes(Duration::from_secs(3600));
        w.keep_closed_audio();
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        // Exactly one full chunk: closed and fsynced, its frame count not yet
        // written.
        w.append(Track::Mic, 0, &ramp(100, 0.5)).unwrap();
        let dir = w.dir().to_path_buf();
        let chunk = w.manifest().mic.chunks[0].clone();
        assert_eq!(chunk.frames, Some(100));
        assert_eq!(load_manifest(&dir).unwrap().mic.chunks[0].frames, None);
        assert_eq!(
            w.take_closed_audio(Track::Mic, chunk.seq).unwrap(),
            read_chunk(&dir, Track::Mic, &chunk).unwrap()
        );
        assert!(w.take_closed_audio(Track::Mic, chunk.seq).is_none());
        std::mem::forget(w);

        let m = recover(&dir).unwrap();
        assert_eq!(m.mic.chunks.len(), 1);
        assert_eq!(m.mic.chunks[0].frames, Some(100));
        assert_eq!(m.mic.chunks[0].host_start_ns, 0);
        assert!(m.mic.chunks[0].owned);
        assert!(m.mic.chunks[0].mark.is_some());
        assert!(m.mic.checkpoint_mark.is_some());
        assert_eq!(
            read_chunk(&dir, Track::Mic, &m.mic.chunks[0]).unwrap(),
            ramp(100, 0.5)
        );
        remove(&dir).unwrap();
        assert!(!dir.exists(), "verified journal removal should clean up");
    }

    /// Rolling into the next chunk writes the close with the opening, and a
    /// deferred close is written once its delay is over.
    #[test]
    fn rollover_and_flush_keep_the_disk_manifest_current() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.defer_close_writes(Duration::ZERO);
        w.begin_segment(Track::System, 0, None, 100, 0).unwrap();
        w.append(Track::System, 0, &ramp(150, 0.0)).unwrap();
        let on_disk = load_manifest(w.dir()).unwrap();
        assert_eq!(on_disk.system.chunks[0].frames, Some(100));
        assert_eq!(on_disk.system.chunks[1].frames, None);
        // Create, segment, first chunk, then the close and the next opening
        // in one write.
        let before = w.stats();
        assert_eq!(before.manifest_writes, 4);
        assert_eq!(before.chunk_fsyncs, 1);
        assert_eq!(before.audio_bytes, 600);

        w.defer_close_writes(Duration::from_millis(1));
        w.append(Track::System, 1_500_000_000, &ramp(50, 150.0))
            .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        w.flush_due().unwrap();
        let on_disk = load_manifest(w.dir()).unwrap();
        assert_eq!(on_disk.system.chunks[1].frames, Some(100));
        assert_eq!(on_disk, *w.manifest());
        let after = w.stats();
        assert_eq!(after.manifest_writes, 5);
        assert_eq!(after.chunk_fsyncs, 2);
        // The flush wrote exactly the manifest now on disk.
        assert_eq!(
            after.manifest_bytes - before.manifest_bytes,
            fs::metadata(w.dir().join(MANIFEST_FILE)).unwrap().len()
        );
    }

    #[test]
    fn r59_recovery_never_trims_unowned_chunk_and_remove_keeps_unlisted_chunks() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        w.append(Track::Mic, 0, &ramp(3, 1.0)).unwrap();
        let dir = w.dir().to_owned();
        std::mem::forget(w);

        // Append 1 torn partial byte (13 bytes total) and mark chunk as unowned (pre-upgrade).
        let chunk_file = chunk_path(&dir, Track::Mic, 0);
        let mut bytes = fs::read(&chunk_file).unwrap();
        bytes.push(0xAB);
        fs::write(&chunk_file, &bytes).unwrap();
        let mpath = dir.join(MANIFEST_FILE);
        let mut raw: serde_json::Value = broscribe_core::fsutil::read_json(&mpath).unwrap();
        raw["mic"]["chunks"][0]
            .as_object_mut()
            .unwrap()
            .remove("owned");
        broscribe_core::fsutil::write_json_atomic(&mpath, &raw).unwrap();

        let recovered = recover(&dir).unwrap();
        assert_eq!(
            fs::metadata(&chunk_file).unwrap().len(),
            13,
            "unowned chunk must never be trimmed"
        );
        assert_eq!(recovered.mic.chunks[0].frames, Some(3));
        assert_eq!(
            read_chunk(&dir, Track::Mic, &recovered.mic.chunks[0]).unwrap(),
            ramp(3, 1.0)
        );

        // Now test a current-version stopped journal with an unlisted chunk dropped in.
        let root2 = tempfile::tempdir().unwrap();
        let mut w2 = writer(root2.path());
        w2.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        w2.append(Track::Mic, 0, &ramp(10, 0.0)).unwrap();
        let dir2 = w2.dir().to_owned();
        w2.finish(1_000_000_000, "user").unwrap();
        let listed = chunk_path(&dir2, Track::Mic, 0);
        let unlisted = chunk_path(&dir2, Track::Mic, 99);
        fs::write(&unlisted, b"restored chunk").unwrap();
        remove(&dir2).unwrap();
        assert!(!listed.exists(), "listed chunk should be removed");
        assert_eq!(
            fs::read(&unlisted).unwrap(),
            b"restored chunk",
            "unlisted chunk must stay"
        );
        assert!(dir2.is_dir(), "folder with unlisted chunk must stay");
    }

    /// Every chunk entry of `track` as listed on disk.
    fn r61_listed(dir: &Path) -> Vec<ChunkEntry> {
        load_manifest(dir).unwrap().mic.chunks
    }

    #[test]
    fn r61_a_restored_file_where_a_chunk_could_not_be_created_is_never_adopted() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        let dir = w.dir().to_owned();
        let path = chunk_path(&dir, Track::Mic, 0);
        let restored = [9u8; 13];
        fs::write(&path, restored).unwrap();
        assert!(w.append(Track::Mic, 0, &ramp(3, 1.0)).is_err());
        std::mem::forget(w);

        let m = recover(&dir).unwrap();
        assert!(m.mic.chunks.iter().all(|c| !c.owned && c.mark.is_none()));
        assert_eq!(fs::read(&path).unwrap(), restored, "never trimmed");
        remove(&dir).unwrap();
        assert_eq!(fs::read(&path).unwrap(), restored, "never removed");
    }

    #[test]
    fn r61_a_chunk_replaced_after_a_crash_is_never_trimmed_marked_or_removed() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        w.append(Track::Mic, 0, &ramp(3, 1.0)).unwrap();
        let dir = w.dir().to_owned();
        std::mem::forget(w);
        let path = chunk_path(&dir, Track::Mic, 0);
        assert!(r61_listed(&dir)[0].owned, "listed once created");
        // A restore puts another file at the listed path.
        fs::remove_file(&path).unwrap();
        let restored = [5u8; 13];
        fs::write(&path, restored).unwrap();

        let m = recover(&dir).unwrap();
        let chunk = &m.mic.chunks[0];
        assert!(!chunk.owned && chunk.mark.is_none(), "{chunk:?}");
        assert_eq!(fs::read(&path).unwrap(), restored, "never trimmed");
        remove(&dir).unwrap();
        assert_eq!(fs::read(&path).unwrap(), restored, "never removed");
    }

    #[test]
    fn r65_an_open_chunk_ahead_of_its_checkpoint_is_recovered_and_removed() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        w.append(Track::Mic, 0, &ramp(3, 1.0)).unwrap();
        let dir = w.dir().to_owned();
        std::mem::forget(w);
        let path = chunk_path(&dir, Track::Mic, 0);
        let mut torn = OpenOptions::new().append(true).open(&path).unwrap();
        torn.write_all(&4.0_f32.to_le_bytes()).unwrap();
        torn.write_all(&[1]).unwrap();
        drop(torn);
        let m = recover(&dir).unwrap();
        let chunk = &m.mic.chunks[0];
        assert!(chunk.owned && chunk.mark.is_some(), "{chunk:?}");
        assert_eq!(chunk.frames, Some(4));
        assert_eq!(fs::metadata(&path).unwrap().len(), 16, "torn byte dropped");
        remove(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn offline_metadata_cleanup_removes_only_the_matching_checkpoint() {
        let root = tempfile::tempdir().unwrap();
        let mut writer = writer(root.path());
        for track in Track::ALL {
            writer.begin_segment(track, 0, None, 100, 0).unwrap();
            writer.append(track, 0, &ramp(3, 1.0)).unwrap();
        }
        let dir = writer.dir().to_owned();
        std::mem::forget(writer);
        recover(&dir).unwrap();
        let proof = |track: Track| {
            dir.join(track.as_str())
                .join(broscribe_core::cleanup::OPEN_CHUNK_PROOF)
        };
        let restored = b"restored checkpoint";
        fs::write(proof(Track::System), restored).unwrap();

        let expected = vec![proof(Track::Mic)];
        assert_eq!(clean_offline_files(&dir, false, false).unwrap(), expected);
        assert!(proof(Track::Mic).exists());
        assert_eq!(clean_offline_files(&dir, false, true).unwrap(), expected);
        assert!(!proof(Track::Mic).exists());
        assert_eq!(fs::read(proof(Track::System)).unwrap(), restored);
        for track in Track::ALL {
            assert!(chunk_path(&dir, track, 0).exists());
        }
    }

    #[test]
    fn r61_an_entry_marked_owned_without_its_creation_record_is_never_adopted() {
        // An earlier build listed `owned` before creating the file.
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        w.append(Track::Mic, 0, &ramp(3, 1.0)).unwrap();
        let dir = w.dir().to_owned();
        std::mem::forget(w);
        let mpath = dir.join(MANIFEST_FILE);
        let mut raw: serde_json::Value = broscribe_core::fsutil::read_json(&mpath).unwrap();
        raw["mic"]["chunks"][0]
            .as_object_mut()
            .unwrap()
            .remove("file_id");
        broscribe_core::fsutil::write_json_atomic(&mpath, &raw).unwrap();
        let path = chunk_path(&dir, Track::Mic, 0);
        let restored = [3u8; 13];
        fs::write(&path, restored).unwrap();

        let m = recover(&dir).unwrap();
        assert!(!m.mic.chunks[0].owned && m.mic.chunks[0].mark.is_none());
        assert_eq!(fs::read(&path).unwrap(), restored);
        remove(&dir).unwrap();
        assert_eq!(fs::read(&path).unwrap(), restored);
    }

    #[test]
    fn r61_manifest_writes_never_truncate_an_existing_file() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        w.append(Track::Mic, 0, &ramp(3, 1.0)).unwrap();
        let dir = w.dir().to_owned();
        std::mem::forget(w);
        // A restore left audio at the name the old writer used for its temp.
        let old_temp = dir.join(format!("{MANIFEST_FILE}.tmp"));
        fs::write(&old_temp, b"restored audio").unwrap();

        recover(&dir).unwrap();
        assert_eq!(fs::read(&old_temp).unwrap(), b"restored audio");
        let mut names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["mic", "session.json", "session.json.tmp", "system"],
            "no temp left behind"
        );
    }

    #[test]
    fn r66_offline_cleanup_verifies_saved_marker_identity_and_proof() {
        // Unverified / wrong-capture marker and proof must stay untouched.
        let root = tempfile::tempdir().unwrap();
        let w = writer(root.path());
        let dir = w.dir().to_owned();
        drop(w);
        let saved = dir.join(".broscribe-saved.json");
        let proof = broscribe_core::cleanup::journal_proof_path(&saved);
        let wrong = broscribe_core::ledger::Mark::Capture {
            session: "other-session".into(),
            started_at: "2026-12-06T10:00:00Z".into(),
            library: None,
        };
        broscribe_core::cleanup::write_journal_metadata(&saved, &wrong).unwrap();
        assert!(clean_offline_files(&dir, false, false).unwrap().is_empty());
        assert!(clean_offline_files(&dir, false, true).unwrap().is_empty());
        assert!(saved.is_file());
        assert!(proof.is_file());

        // Matching capture identity + proof: verified in dry-run and removed on apply.
        let mark = broscribe_core::ledger::capture_mark(&dir).unwrap();
        broscribe_core::cleanup::write_journal_metadata(&saved, &mark).unwrap();
        let listed = clean_offline_files(&dir, false, false).unwrap();
        assert!(
            listed.contains(&saved),
            "dry-run must verify saved marker: {listed:?}"
        );
        assert!(
            listed.contains(&proof),
            "dry-run must verify saved proof: {listed:?}"
        );
        assert!(saved.is_file() && proof.is_file());

        let removed = clean_offline_files(&dir, false, true).unwrap();
        assert!(
            removed.contains(&saved),
            "apply must remove saved marker: {removed:?}"
        );
        assert!(
            removed.contains(&proof),
            "apply must remove saved proof: {removed:?}"
        );
        assert!(!saved.exists());
        assert!(!proof.exists());
        assert!(
            !dir.join(MANIFEST_FILE).exists(),
            "apply must clear manifest alongside verified saved marker"
        );
    }

    /// B42-2 / A42-4: a saved-session ledger proves the session finished, but
    /// never makes another capture's marker and proof this journal's to delete.
    #[test]
    fn r67_offline_cleanup_keeps_foreign_marker_despite_saved_ledger() {
        use broscribe_core::ledger::{Ledger, Mark, Owner, Store};
        let root = tempfile::tempdir().unwrap();
        let w = writer(root.path());
        let dir = w.dir().to_owned();
        drop(w);
        let marker = dir.join(broscribe_core::lifecycle::SAVED_JOURNAL);
        let proof = broscribe_core::cleanup::journal_proof_path(&marker);
        let foreign = Mark::Capture {
            session: "unrelated-session".into(),
            started_at: "2026-12-01T10:00:00Z".into(),
            library: None,
        };
        broscribe_core::cleanup::write_journal_metadata(&marker, &foreign).unwrap();
        let mut saved = Ledger::new(Owner::Session("s1".into()));
        saved.saved_capture = Some(broscribe_core::ledger::capture_mark(&dir).unwrap());
        Store::journal(root.path(), &root.path().join("library"))
            .write(&saved)
            .unwrap();
        assert!(broscribe_core::lifecycle::retained_journal_is_finished(&dir).unwrap());
        for apply in [false, true] {
            let verified = clean_offline_files(&dir, false, apply).unwrap();
            assert!(!verified.contains(&marker) && !verified.contains(&proof));
        }
        assert!(marker.is_file() && proof.is_file());
        assert!(dir.join(MANIFEST_FILE).is_file());
    }

    /// B42-1: uninstall removes journal evidence only with its proof; an
    /// unproven or changed file stays for the generic pass to report.
    #[test]
    fn r67_offline_cleanup_removes_only_proven_journal_evidence() {
        use broscribe_core::cleanup::VISUAL_CONTEXT;

        let root = tempfile::tempdir().unwrap();
        let w = writer(root.path());
        let dir = w.dir().to_owned();
        drop(w);
        let path = |name: &str| dir.join(name);
        let proof = |name: &str| broscribe_core::cleanup::journal_proof_path(&dir.join(name));
        broscribe_core::cleanup::write_journal_metadata(&path("roster.json"), &["owned"]).unwrap();
        broscribe_core::cleanup::write_journal_metadata(&path(VISUAL_CONTEXT), &["BUG-42"])
            .unwrap();
        broscribe_core::cleanup::write_journal_metadata(&path("calendar.json"), &["x"]).unwrap();
        fs::write(path("calendar.json"), b"[\"y\"]").unwrap();
        fs::write(path("captions.jsonl"), b"restored personal file").unwrap();
        // A title and its valid proof copied from another capture's journal.
        let other = JournalWriter::create(root.path(), "s2", SessionMeta::default(), 1.0, 42)
            .unwrap()
            .dir()
            .to_owned();
        let title = |dir: &Path| dir.join(broscribe_core::lifecycle::SESSION_TITLE);
        broscribe_core::cleanup::write_journal_metadata(
            &title(&other),
            &broscribe_core::lifecycle::SessionTitle {
                title: "Other capture".into(),
                set_at: broscribe_core::schema::now(),
            },
        )
        .unwrap();
        for file in [
            title(&other),
            broscribe_core::cleanup::journal_proof_path(&title(&other)),
        ] {
            fs::copy(&file, dir.join(file.file_name().unwrap())).unwrap();
        }
        assert!(
            broscribe_core::lifecycle::owned_journal_file(&dir, "title.json")
                .unwrap()
                .is_none()
        );
        let expected = vec![
            path("roster.json"),
            proof("roster.json"),
            path(VISUAL_CONTEXT),
            proof(VISUAL_CONTEXT),
        ];
        assert_eq!(clean_offline_files(&dir, false, false).unwrap(), expected);
        assert!(path(VISUAL_CONTEXT).is_file() && proof(VISUAL_CONTEXT).is_file());
        assert_eq!(clean_offline_files(&dir, false, true).unwrap(), expected);
        assert!(!path(VISUAL_CONTEXT).exists() && !proof(VISUAL_CONTEXT).exists());
        assert!(!path("roster.json").exists() && !proof("roster.json").exists());
        assert_eq!(fs::read(path("calendar.json")).unwrap(), b"[\"y\"]");
        assert!(proof("calendar.json").is_file());
        assert_eq!(
            fs::read(path("captions.jsonl")).unwrap(),
            b"restored personal file"
        );
        assert!(path("title.json").is_file() && proof("title.json").is_file());
    }

    #[cfg(debug_assertions)]
    #[test]
    fn visual_context_cleanup_resumes_only_with_this_captures_proof() {
        use broscribe_core::cleanup::{VISUAL_CONTEXT, journal_proof_path, write_journal_metadata};
        let root = tempfile::tempdir().unwrap();
        let w = writer(root.path());
        let dir = w.dir().to_owned();
        w.finish(100, "stop").unwrap();
        let text = dir.join(VISUAL_CONTEXT);
        write_journal_metadata(&text, &["BUG-42"]).unwrap();
        let proof = journal_proof_path(&text);
        broscribe_core::fsutil::fail_next_dir_sync_for(Some("s1"));
        assert!(remove(&dir).is_err());
        assert!(!text.exists() && proof.is_file());

        let expected = fs::read(&proof).unwrap();
        let other =
            JournalWriter::create(root.path(), "s2", SessionMeta::default(), 1.0, 42).unwrap();
        let foreign = other.dir().join(VISUAL_CONTEXT);
        write_journal_metadata(&foreign, &["BUG-42"]).unwrap();
        fs::copy(journal_proof_path(&foreign), &proof).unwrap();
        assert!(clean_offline_files(&dir, true, true).unwrap().is_empty());
        assert!(proof.is_file());

        fs::write(&proof, expected).unwrap();
        for apply in [false, true] {
            let listed = clean_offline_files(&dir, true, apply).unwrap();
            assert_eq!(listed, std::slice::from_ref(&proof));
            assert_eq!(proof.is_file(), !apply);
        }
        remove(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn visual_context_restored_after_preview_is_left_for_manual_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let dir = writer(root.path()).dir().to_owned();
        let path = dir.join(broscribe_core::cleanup::VISUAL_CONTEXT);
        let proof = broscribe_core::cleanup::journal_proof_path(&path);
        broscribe_core::cleanup::write_journal_metadata(&path, &["BUG-42"]).unwrap();
        assert!(
            clean_offline_files(&dir, true, false)
                .unwrap()
                .contains(&path)
        );
        let mut restored = fs::read(&path).unwrap();
        let last_digit = restored.iter_mut().find(|byte| **byte == b'2').unwrap();
        *last_digit = b'3';
        fs::write(&path, &restored).unwrap();
        let removed = clean_offline_files(&dir, true, true).unwrap();
        assert!(!removed.contains(&path) && !removed.contains(&proof));
        assert_eq!(fs::read(path).unwrap(), restored);
        assert!(proof.is_file());
    }

    #[test]
    fn empty_append_does_not_open_chunk_or_shift_expected_time() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::Mic, 0, None, 1_000, 0).unwrap();
        assert!(w.append(Track::Mic, 50_000_000, &[]).unwrap());
        assert!(w.manifest().mic.chunks.is_empty());
        assert!(w.append(Track::Mic, 0, &[0.25; 100]).unwrap());
        assert!(w.append(Track::Mic, 9_000_000_000, &[]).unwrap());
        // Next contiguous block at 100 ms must not be flagged as after_gap.
        assert!(w.append(Track::Mic, 100_000_000, &[0.5; 100]).unwrap());
        assert_eq!(w.manifest().mic.chunks.len(), 1);
        assert!(!w.manifest().mic.chunks[0].after_gap);
    }

    #[test]
    fn acknowledged_sub_checkpoint_appends_survive_crash_recovery() {
        let root = tempfile::tempdir().unwrap();
        let started_at = DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .to_utc();
        let mut w = JournalWriter::create_with_started_at(
            root.path(),
            "buf-crash",
            SessionMeta::default(),
            5.0,
            42,
            started_at,
        )
        .unwrap();
        assert_eq!(w.stats().manifest_writes, 1);
        assert_eq!(w.manifest().started_at, started_at);
        w.begin_segment_with_device(
            Track::Mic,
            0,
            Some("Built-in Mic".into()),
            Some("mic-1".into()),
            16_000,
            0,
        )
        .unwrap();
        assert_eq!(w.stats().manifest_writes, 2);
        assert_eq!(
            w.manifest().mic.segments[0].device_id.as_deref(),
            Some("mic-1")
        );
        // First append triggers the initial checkpoint; subsequent sub-checkpoint
        // appends must also reach the OS before returning so a daemon crash
        // preserves every acknowledged frame.
        w.append(Track::Mic, 0, &[0.25; 160]).unwrap();
        w.append(Track::Mic, 10_000_000, &[0.5; 160]).unwrap();
        w.append(Track::Mic, 20_000_000, &[0.75; 160]).unwrap();
        let dir = w.dir().to_owned();
        // Simulate crash without calling finish() or close().
        std::mem::forget(w);
        let recovered = recover(&dir).unwrap();
        assert_eq!(recovered.state, SessionState::Stopped);
        assert_eq!(recovered.mic.chunks.len(), 1);
        assert!(recovered.mic.chunks[0].owned);
        assert!(recovered.mic.chunks[0].mark.is_some());
        assert_eq!(recovered.mic.chunks[0].frames, Some(480));
        let samples = read_chunk(&dir, Track::Mic, &recovered.mic.chunks[0]).unwrap();
        let mut expected = Vec::with_capacity(480);
        expected.extend_from_slice(&[0.25; 160]);
        expected.extend_from_slice(&[0.5; 160]);
        expected.extend_from_slice(&[0.75; 160]);
        assert_eq!(samples, expected);
    }

    #[test]
    fn wal_replay_recovers_chunks_ignores_torn_tail_and_compacts_cleanly() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.defer_close_writes(Duration::from_secs(60));
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        // Write 65 chunks (each 100 samples = 1 s) so chunk 0 writes session.json,
        // chunks 1..=60 append to session.wal, chunk 61 compacts back to
        // session.json (removing session.wal), and chunks 62..64 create a fresh WAL.
        for i in 0..65u64 {
            let block = ramp(100, (i * 100) as f32);
            w.append(Track::Mic, i * 1_000_000_000, &block).unwrap();
            if i == 1 {
                assert!(
                    w.dir().join(WAL_FILE).is_file(),
                    "chunk 1 should open session.wal"
                );
            }
            if i == (WAL_COMPACT_INTERVAL as u64) + 1 {
                assert!(
                    !w.dir().join(WAL_FILE).exists(),
                    "compaction should fold WAL into session.json and delete session.wal"
                );
            }
        }
        // Leave chunk 65 open with 25 frames in the new WAL.
        w.append(Track::Mic, 65 * 1_000_000_000, &ramp(25, 6500.0))
            .unwrap();
        let dir = w.dir().to_owned();
        assert!(dir.join(WAL_FILE).is_file());
        // Verify full-chunk pre-seeded hash marks match `full_file_mark` exactly.
        for chunk in &w.manifest().mic.chunks[..65] {
            let path = chunk_path(&dir, Track::Mic, chunk.seq);
            assert_eq!(
                chunk.mark.as_ref(),
                Some(&broscribe_core::ledger::full_file_mark(&path).unwrap())
            );
        }
        // Append a torn incomplete JSON line (no trailing `\n`) to simulate a
        // crash mid-WAL-write.
        let mut wal = OpenOptions::new()
            .append(true)
            .open(dir.join(WAL_FILE))
            .unwrap();
        wal.write_all(br#"{"op":"open_chunk","track":"mic""#)
            .unwrap();
        drop(wal);
        std::mem::forget(w);

        let loaded = load_manifest(&dir).unwrap();
        assert_eq!(loaded.mic.chunks.len(), 66);
        assert_eq!(loaded.mic.chunks[64].frames, Some(100));
        assert_eq!(loaded.mic.chunks[65].frames, None);

        let recovered = recover(&dir).unwrap();
        assert_eq!(recovered.state, SessionState::Stopped);
        assert_eq!(recovered.mic.chunks.len(), 66);
        assert_eq!(recovered.mic.chunks[65].frames, Some(25));
        assert!(
            !dir.join(WAL_FILE).exists(),
            "recover must remove verified session.wal after writing session.json"
        );
        let all: Vec<f32> = recovered
            .mic
            .chunks
            .iter()
            .flat_map(|c| read_chunk(&dir, Track::Mic, c).unwrap())
            .collect();
        assert_eq!(all, ramp(6525, 0.0));
        remove(&dir).unwrap();
        assert!(!dir.exists(), "verified journal removal should clean up");
    }

    #[test]
    fn stale_wal_from_older_manifest_is_ignored_and_not_replayed() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        w.append(Track::Mic, 0, &ramp(100, 0.0)).unwrap();
        let dir = w.dir().to_owned();
        let finished = w.finish(1_000_000_000, "user").unwrap();
        // Drop a hash-authenticated stale WAL with a mismatched base_sha256:
        // load_manifest must ignore its records, and recover / remove must
        // clean up the stale owned WAL cleanly.
        let mut stale_buf = Vec::new();
        let mut scratch = Vec::new();
        let mut chain = None;
        let wal_path = dir.join(WAL_FILE);
        append_chained_wal_line(
            &mut stale_buf,
            &mut scratch,
            &mut chain,
            &WalRecord::Header {
                session_id: "s1".into(),
                base_sha256: "0000".into(),
            },
            &wal_path,
        )
        .unwrap();
        append_chained_wal_line(
            &mut stale_buf,
            &mut scratch,
            &mut chain,
            &WalRecord::RemoveEmptyChunk {
                track: Track::Mic,
                seq: 0,
            },
            &wal_path,
        )
        .unwrap();
        fs::write(&wal_path, &stale_buf).unwrap();
        let loaded = load_manifest(&dir).unwrap();
        assert_eq!(loaded, finished);

        // recover() on a stopped session must unlink the stale owned WAL.
        let recovered = recover(&dir).unwrap();
        assert_eq!(recovered, finished);
        assert!(
            !wal_path.exists(),
            "recover must clean up stale session.wal even on stopped sessions"
        );

        // Re-drop the stale WAL and verify journal::remove() cleans the entire folder.
        fs::write(&wal_path, &stale_buf).unwrap();
        remove(&dir).unwrap();
        assert!(
            !dir.exists(),
            "journal::remove must clean up stale session.wal and journal dir"
        );
    }

    #[test]
    fn wal_corrupt_complete_line_keeps_valid_prefix_and_rejects_invalid_transitions() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.defer_close_writes(Duration::from_secs(60));
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        // Chunk 0 writes session.json; chunks 1 and 2 write to session.wal.
        w.append(Track::Mic, 0, &ramp(100, 0.0)).unwrap();
        w.append(Track::Mic, 1_000_000_000, &ramp(100, 100.0))
            .unwrap();
        w.append(Track::Mic, 2_000_000_000, &ramp(50, 200.0))
            .unwrap();
        let dir = w.dir().to_owned();
        let wal_path = dir.join(WAL_FILE);
        let good_wal = fs::read(&wal_path).unwrap();
        std::mem::forget(w);

        // A corrupt/zeroed complete line mid-WAL (followed by another line)
        // must stop replay cleanly at the valid authenticated prefix rather
        // than bricking automatic recovery with Error::Schema.
        let mut with_corrupt = good_wal.clone();
        with_corrupt.extend_from_slice(b"\0\0\0corrupt-complete-line\n{\"op\":\"open_chunk\"}\n");
        fs::write(&wal_path, &with_corrupt).unwrap();
        let loaded = load_manifest(&dir).unwrap();
        assert_eq!(loaded.mic.chunks.len(), 3);
        assert_eq!(loaded.mic.chunks[1].frames, Some(100));

        let manifest_bytes = fs::read(dir.join(MANIFEST_FILE)).unwrap();
        let write_wal_ops = |ops: &[WalRecord]| {
            let mut buf = Vec::new();
            let mut sc = Vec::new();
            let mut ch = None;
            let base = broscribe_core::schema::sha256_hex(&manifest_bytes);
            append_chained_wal_line(
                &mut buf,
                &mut sc,
                &mut ch,
                &WalRecord::Header {
                    session_id: "s1".into(),
                    base_sha256: base,
                },
                &wal_path,
            )
            .unwrap();
            for op in ops {
                append_chained_wal_line(&mut buf, &mut sc, &mut ch, op, &wal_path).unwrap();
            }
            fs::write(&wal_path, &buf).unwrap();
        };

        // Chunk 0 is open in the base manifest. Only the open chunk can be removed.
        write_wal_ops(&[WalRecord::RemoveEmptyChunk {
            track: Track::Mic,
            seq: 0,
        }]);
        assert!(load_manifest(&dir).unwrap().mic.chunks.is_empty());

        write_wal_ops(&[
            WalRecord::CloseChunk {
                track: Track::Mic,
                seq: 0,
                frames: 100,
                mark: None,
                checkpoint_mark: None,
            },
            WalRecord::RemoveEmptyChunk {
                track: Track::Mic,
                seq: 0,
            },
        ]);
        assert!(
            matches!(load_manifest(&dir), Err(Error::Schema(_))),
            "RemoveEmptyChunk targeting a closed chunk must be rejected"
        );

        // Duplicate CloseChunk on an already-closed chunk must be rejected.
        write_wal_ops(&[
            WalRecord::CloseChunk {
                track: Track::Mic,
                seq: 0,
                frames: 100,
                mark: None,
                checkpoint_mark: None,
            },
            WalRecord::CloseChunk {
                track: Track::Mic,
                seq: 0,
                frames: 50,
                mark: None,
                checkpoint_mark: None,
            },
        ]);
        assert!(
            matches!(load_manifest(&dir), Err(Error::Schema(_))),
            "duplicate CloseChunk must be rejected"
        );

        // OpenChunk naming an unknown segment index must be rejected.
        write_wal_ops(&[WalRecord::OpenChunk {
            track: Track::Mic,
            entry: ChunkEntry {
                seq: 1,
                segment: 99,
                host_start_ns: 1_000_000_000,
                frames: None,
                after_gap: false,
                recovered: false,
                owned: true,
                file_id: None,
                original_file_id: None,
                mark: None,
            },
        }]);
        assert!(
            matches!(load_manifest(&dir), Err(Error::Schema(_))),
            "OpenChunk for unknown segment must be rejected"
        );

        // OpenChunk with duplicate/non-monotonic seq (seq 0 already in base) must be rejected.
        write_wal_ops(&[WalRecord::OpenChunk {
            track: Track::Mic,
            entry: ChunkEntry {
                seq: 0,
                segment: 0,
                host_start_ns: 1_000_000_000,
                frames: None,
                after_gap: false,
                recovered: false,
                owned: true,
                file_id: None,
                original_file_id: None,
                mark: None,
            },
        }]);
        assert!(
            matches!(load_manifest(&dir), Err(Error::Schema(_))),
            "OpenChunk with non-monotonic seq must be rejected"
        );

        // Restore valid WAL with corrupt tail and verify recover() succeeds cleanly.
        fs::write(&wal_path, &with_corrupt).unwrap();
        let recovered = recover(&dir).unwrap();
        assert_eq!(recovered.state, SessionState::Stopped);
        assert_eq!(recovered.mic.chunks.len(), 3);
        assert_eq!(recovered.mic.chunks[2].frames, Some(50));
        assert!(!wal_path.exists());
    }

    #[cfg(debug_assertions)]
    #[test]
    fn failed_compaction_dir_sync_retains_wal_until_next_durable_save() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.defer_close_writes(Duration::from_secs(60));
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        // Open chunk 0 (session.json) and chunk 1 (creates session.wal).
        w.append(Track::Mic, 0, &ramp(100, 0.0)).unwrap();
        w.append(Track::Mic, 1_000_000_000, &ramp(100, 100.0))
            .unwrap();
        let dir = w.dir().to_owned();
        let wal_path = dir.join(WAL_FILE);
        assert!(wal_path.is_file());

        // Inject a post-rename directory sync failure on the next session.json save
        // (`set_meta` calls `save()` directly without an automatic rollback re-save).
        broscribe_core::fsutil::fail_next_dir_sync_for(Some(MANIFEST_FILE));
        let err = w.set_meta(SessionMeta::default());
        assert!(err.is_err(), "injected dir sync failure must return Err");
        assert!(
            wal_path.is_file(),
            "session.wal must stay on disk when compaction dir sync fails"
        );

        // Next chunk turnover must force a durable full save (not WAL append)
        // and unlink session.wal only after that save succeeds durably.
        w.append(Track::Mic, 2_000_000_000, &ramp(100, 200.0))
            .unwrap();
        assert!(
            !wal_path.exists(),
            "subsequent durable save must remove retained stale session.wal"
        );
        let finished = w.finish(3_000_000_000, "user").unwrap();
        assert_eq!(finished.mic.chunks.len(), 3);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn failed_finish_dir_sync_retains_wal_and_recovery_cleans_up_after_sync() {
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.defer_close_writes(Duration::from_secs(60));
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        w.append(Track::Mic, 0, &ramp(100, 0.0)).unwrap();
        w.add_dropped(Track::Mic, 12);
        w.append(Track::Mic, 1_000_000_000, &ramp(100, 100.0))
            .unwrap();
        let dir = w.dir().to_owned();
        let wal_path = dir.join(WAL_FILE);
        assert!(wal_path.is_file());
        // WAL replay preserves dropped_frames across WAL-only turnovers.
        assert_eq!(load_manifest(&dir).unwrap().mic.dropped_frames, 12);

        // Fail post-rename dir sync during finish(): stopped session.json is
        // visible on disk while session.wal stays retained until recovery syncs.
        broscribe_core::fsutil::fail_next_dir_sync_for(Some(MANIFEST_FILE));
        let err = w.finish(2_000_000_000, "user");
        assert!(err.is_err());
        assert!(
            wal_path.is_file(),
            "finish() must retain session.wal when post-rename dir sync fails"
        );

        // If recovery's own directory sync fails, it must return Err and keep
        // session.wal on disk (proving sync_dir(dir)? runs before unlinking).
        broscribe_core::fsutil::fail_next_dir_sync_for(Some("s1"));
        assert!(
            recover(&dir).is_err(),
            "recover must propagate directory sync failure before unlinking stale WAL"
        );
        assert!(
            wal_path.is_file(),
            "stale session.wal must remain on disk if recovery dir sync fails"
        );

        // Subsequent recovery succeeds cleanly, syncs the directory, and
        // removes the verified WAL.
        let recovered = recover(&dir).unwrap();
        assert_eq!(recovered.state, SessionState::Stopped);
        assert_eq!(recovered.mic.chunks.len(), 2);
        assert_eq!(recovered.mic.dropped_frames, 12);
        assert!(
            !wal_path.exists(),
            "recovery must unlink stale session.wal after syncing the stopped manifest dir"
        );
    }

    #[cfg(unix)]
    fn shift_manifest_dev(dir: &Path) {
        let mpath = dir.join(MANIFEST_FILE);
        let mut raw: serde_json::Value = broscribe_core::fsutil::read_json(&mpath).unwrap();
        let fid = raw["mic"]["chunks"][0]["file_id"].as_str().unwrap();
        let (dev, ino) = fid.split_once('-').unwrap();
        let shifted = u64::from_str_radix(dev, 16).unwrap() ^ 1;
        raw["mic"]["chunks"][0]["file_id"] = serde_json::json!(format!("{shifted:x}-{ino}"));
        broscribe_core::fsutil::write_json_atomic(&mpath, &raw).unwrap();
    }

    #[cfg(unix)]
    fn replace_chunk_inode(chunk: &Path) -> Vec<u8> {
        use std::os::unix::fs::MetadataExt as _;

        let bytes = fs::read(chunk).unwrap();
        let original = File::open(chunk).unwrap();
        let replacement = chunk.with_file_name("replacement.tmp");
        fs::write(&replacement, &bytes).unwrap();
        fs::rename(&replacement, chunk).unwrap();
        assert_ne!(
            fs::metadata(chunk).unwrap().ino(),
            original.metadata().unwrap().ino()
        );
        bytes
    }

    #[cfg(unix)]
    #[test]
    fn offline_cleanup_accepts_shifted_st_dev_and_rejects_replaced_inode() {
        // Positive: shifted st_dev with exact st_ino and mark verifies and removes.
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        w.append(Track::Mic, 0, &ramp(20, 1.0)).unwrap();
        let dir = w.dir().to_owned();
        w.finish(1_000_000_000, "user").unwrap();
        let chunk = chunk_path(&dir, Track::Mic, 0);
        shift_manifest_dev(&dir);

        let listed = clean_offline_files(&dir, true, false).unwrap();
        assert!(
            listed.contains(&chunk),
            "dry-run must verify chunk: {listed:?}"
        );
        assert!(chunk.is_file());
        let removed = clean_offline_files(&dir, true, true).unwrap();
        assert!(
            removed.contains(&chunk),
            "apply must remove chunk: {removed:?}"
        );
        assert!(!chunk.exists());

        // Negative: replaced file with identical bytes (new st_ino) is refused.
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        w.append(Track::Mic, 0, &ramp(20, 1.0)).unwrap();
        let dir = w.dir().to_owned();
        w.finish(1_000_000_000, "user").unwrap();
        let chunk = chunk_path(&dir, Track::Mic, 0);
        shift_manifest_dev(&dir);
        let bytes = replace_chunk_inode(&chunk);

        assert!(
            !clean_offline_files(&dir, true, false)
                .unwrap()
                .contains(&chunk)
        );
        assert!(
            !clean_offline_files(&dir, true, true)
                .unwrap()
                .contains(&chunk)
        );
        assert_eq!(fs::read(&chunk).unwrap(), bytes);
    }

    #[cfg(unix)]
    #[test]
    fn crash_recovery_accepts_shifted_st_dev_and_rejects_replaced_inode() {
        // Positive: open chunk with .open-checkpoint and shifted st_dev recovers & cleans up.
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        w.append(Track::Mic, 0, &ramp(10, 1.0)).unwrap();
        let dir = w.dir().to_owned();
        std::mem::forget(w);
        assert!(!dir.join(WAL_FILE).exists());
        let chunk = chunk_path(&dir, Track::Mic, 0);
        // Append one torn byte to confirm recovery trims verified shifted-st_dev chunks.
        OpenOptions::new()
            .append(true)
            .open(&chunk)
            .unwrap()
            .write_all(&[0xAA])
            .unwrap();
        shift_manifest_dev(&dir);

        let recovered = recover(&dir).unwrap();
        assert!(recovered.mic.chunks[0].owned);
        assert!(recovered.mic.chunks[0].mark.is_some());
        assert!(recovered.mic.checkpoint_mark.is_some());
        assert_eq!(recovered.mic.chunks[0].frames, Some(10));
        assert_eq!(fs::metadata(&chunk).unwrap().len(), 40);
        remove(&dir).unwrap();
        assert!(!dir.exists());

        // Negative: replaced open chunk with identical bytes (new st_ino) is refused.
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        w.append(Track::Mic, 0, &ramp(10, 1.0)).unwrap();
        let dir = w.dir().to_owned();
        std::mem::forget(w);
        let chunk = chunk_path(&dir, Track::Mic, 0);
        shift_manifest_dev(&dir);
        let bytes = replace_chunk_inode(&chunk);

        let recovered = recover(&dir).unwrap();
        assert!(!recovered.mic.chunks[0].owned);
        assert!(recovered.mic.chunks[0].file_id.is_none());
        assert!(recovered.mic.chunks[0].mark.is_none());
        remove(&dir).unwrap();
        assert_eq!(fs::read(&chunk).unwrap(), bytes);
    }

    #[test]
    fn crash_recovery_derives_stopped_at_from_started_at_and_host_endpoint_retaining_pauses() {
        let root = tempfile::tempdir().unwrap();
        let started_at: DateTime<Utc> = "2026-11-25T09:00:00Z".parse().unwrap();
        let mut w = JournalWriter::create_with_started_at(
            root.path(),
            "recovered-endpoint",
            SessionMeta::default(),
            5.0,
            std::process::id(),
            started_at,
        )
        .unwrap();
        w.begin_segment(Track::Mic, 0, None, 100, 0).unwrap();
        // 3 minutes of audio, 2-minute pause (3m..5m), then 5 minutes more (5m..10m).
        w.append(Track::Mic, 0, &ramp(100, 1.0)).unwrap();
        w.pause(180_000_000_000).unwrap();
        w.resume(300_000_000_000).unwrap();
        w.append(Track::Mic, 599_000_000_000, &ramp(100, 1.0))
            .unwrap();
        let dir = w.dir().to_owned();
        std::mem::forget(w);

        let recovered = recover(&dir).unwrap();
        assert_eq!(recovered.stop_reason.as_deref(), Some("recovered"));
        assert_eq!(recovered.stopped_ns, Some(600_000_000_000));
        assert_eq!(
            recovered.stopped_at,
            Some("2026-11-25T09:10:00Z".parse().unwrap()),
            "recovered stopped_at must use started_at + host endpoint rather than Utc::now()"
        );
    }

    #[test]
    fn missing_open_chunk_refuses_recovery_keeping_wal_and_recovers_after_restore() {
        let root = tempfile::tempdir().unwrap();
        let lib_dir = root.path().join("lib");
        fs::create_dir_all(&lib_dir).unwrap();
        let canonical_lib = lib_dir.canonicalize().unwrap();
        let journals = root.path().join("journal");
        let mut w = JournalWriter::create(
            &journals,
            "missing-open-tail",
            SessionMeta {
                library_root: Some(canonical_lib.clone()),
                ..Default::default()
            },
            1.0,
            std::process::id(),
        )
        .unwrap();
        w.defer_close_writes(std::time::Duration::from_secs(60));
        for track in Track::ALL {
            w.begin_segment(track, 0, None, 100, 0).unwrap();
            w.append(track, 0, &ramp(100, 1.0)).unwrap();
            w.append(track, 1_000_000_000, &ramp(60, 2.0)).unwrap();
        }
        let dir = w.dir().to_owned();
        std::mem::forget(w);

        let sys_tail = chunk_path(&dir, Track::System, 1);
        let away = root.path().join("temporarily-away");
        let wal = dir.join(WAL_FILE);
        let proof = dir
            .join("system")
            .join(broscribe_core::cleanup::OPEN_CHUNK_PROOF);
        assert!(wal.is_file());
        assert!(proof.is_file());

        // Move the open system chunk away temporarily: recovery must fail with a
        // recoverable I/O error and keep session.json (Recording), WAL and proof intact.
        fs::rename(&sys_tail, &away).unwrap();
        let first = recover_orphans(&journals, &canonical_lib).unwrap();
        assert!(first.recovered.is_empty());
        assert_eq!(first.failed.len(), 1);
        assert!(!first.failed[0].corrupt());
        assert!(wal.is_file(), "WAL must remain intact for retry");
        assert!(
            proof.is_file(),
            "checkpoint proof must remain intact for retry"
        );
        assert_eq!(load_manifest(&dir).unwrap().state, SessionState::Recording);

        // Restore the original open system chunk: recovery now recovers all frames.
        fs::rename(&away, &sys_tail).unwrap();
        let recovered = recover(&dir).unwrap();
        assert_eq!(recovered.state, SessionState::Stopped);
        assert!(!wal.exists());
        assert_eq!(recovered.mic.chunks.len(), 2);
        assert_eq!(recovered.system.chunks.len(), 2);
        assert_eq!(recovered.system.chunks[1].frames, Some(60));
        assert!(recovered.system.chunks[1].mark.is_some());
        assert_eq!(
            read_chunk(&dir, Track::System, &recovered.system.chunks[1]).unwrap(),
            ramp(60, 2.0)
        );
    }

    #[test]
    fn empty_open_chunk_survives_manifest_dir_sync_error_and_defers_close_unlink() {
        // 1. Directory sync error after manifest rename publishes an empty
        //    system chunk: keep the empty file so crash recovery still recovers
        //    all intact mic audio idempotently.
        let root = tempfile::tempdir().unwrap();
        let mut w = writer(root.path());
        for track in Track::ALL {
            w.begin_segment(track, 0, None, 16_000, 0).unwrap();
        }
        w.append(Track::Mic, 0, &[0.2; 8_000]).unwrap();
        let dir = w.dir().to_owned();
        broscribe_core::fsutil::fail_next_dir_sync_for(Some(MANIFEST_FILE));
        assert!(w.append(Track::System, 0, &[0.25; 4]).is_err());
        drop(w);

        assert!(chunk_path(&dir, Track::Mic, 0).is_file());
        assert!(chunk_path(&dir, Track::System, 0).is_file());
        for _ in 0..2 {
            let recovered = recover(&dir).unwrap();
            let mic_frames: u64 = recovered
                .track(Track::Mic)
                .chunks
                .iter()
                .map(|c| c.frames.unwrap_or(0))
                .sum();
            assert_eq!(mic_frames, 8_000);
        }

        // 2. Closing an empty open chunk must not unlink its file before
        //    manifest/WAL persistence succeeds; once `finish` saves durably,
        //    the empty file is cleaned up.
        let root2 = tempfile::tempdir().unwrap();
        let mut w2 = writer(root2.path());
        for track in Track::ALL {
            w2.begin_segment(track, 0, None, 16_000, 0).unwrap();
        }
        w2.append(Track::Mic, 0, &[0.2; 8_000]).unwrap();
        let dir2 = w2.dir().to_owned();
        broscribe_core::fsutil::fail_next_dir_sync_for(Some(MANIFEST_FILE));
        assert!(w2.append(Track::System, 0, &[0.25; 4]).is_err());
        let empty_sys = chunk_path(&dir2, Track::System, 0);
        assert!(empty_sys.is_file());
        // Inject a pre-rename error during `finish` so persistence fails after `close()`.
        broscribe_core::fsutil::fail_next_rename_for(Some(MANIFEST_FILE));
        assert!(w2.close(Track::System).is_ok());
        assert!(
            empty_sys.is_file(),
            "empty chunk file must remain on disk until removal is persisted"
        );
        assert!(w2.save().is_err());
        assert!(
            empty_sys.is_file(),
            "failed manifest save must not unlink the empty chunk"
        );
        // Dropping without durable save still recovers cleanly.
        drop(w2);
        let recovered2 = recover(&dir2).unwrap();
        let mic_frames2: u64 = recovered2
            .track(Track::Mic)
            .chunks
            .iter()
            .map(|c| c.frames.unwrap_or(0))
            .sum();
        assert_eq!(mic_frames2, 8_000);
    }

    #[test]
    fn partial_rescue_preview_binds_originals_and_detects_all_mutations() {
        let root = tempfile::tempdir().unwrap();
        let lib_dir = tempfile::tempdir().unwrap();
        let lib_root = lib_dir.path().canonicalize().unwrap();
        let mut w = JournalWriter::create(
            root.path(),
            "s-partial-preview",
            SessionMeta {
                library_root: Some(lib_root.clone()),
                ..SessionMeta::default()
            },
            2.0,
            std::process::id(),
        )
        .unwrap();
        for track in Track::ALL {
            w.begin_segment(track, 0, None, 16_000, 0).unwrap();
            w.append(track, 0, &vec![0.15; 32_000]).unwrap();
        }
        w.append(Track::Mic, 2_000_000_000, &vec![0.2; 16_000])
            .unwrap();
        w.append(Track::System, 2_000_000_000, &vec![0.25; 19_200])
            .unwrap();
        let dir = w.dir().to_owned();
        std::mem::forget(w);

        let sys_open = chunk_path(&dir, Track::System, 1);
        let sys_backup = root.path().join("sys-open.bak");
        fs::rename(&sys_open, &sys_backup).unwrap();

        // Standard recovery refuses with OPEN_CHUNK_MISSING without touching files.
        let manifest_before = fs::read(dir.join(MANIFEST_FILE)).unwrap();
        let wal_before = fs::read(dir.join(WAL_FILE)).ok();
        let err = recover_orphans(root.path(), &lib_root).unwrap();
        assert_eq!(err.failed.len(), 1);
        assert_eq!(err.failed[0].error.code(), OPEN_CHUNK_MISSING);
        assert_eq!(fs::read(dir.join(MANIFEST_FILE)).unwrap(), manifest_before);
        assert_eq!(fs::read(dir.join(WAL_FILE)).ok(), wal_before);

        // Read-only preview reports exact gap with checkpoint minimum and leaves disk untouched.
        let preview = inspect_partial_rescue(&dir, &lib_root).unwrap();
        assert_eq!(preview.missing_chunks.len(), 1);
        assert_eq!(
            preview.missing_chunks[0].track,
            broscribe_core::schema::TrackRole::System
        );
        assert!(preview.missing_chunks[0].at_end);
        assert!(
            preview.missing_chunks[0]
                .known_min_duration_s
                .is_some_and(|s| (s - 1.2).abs() < 0.05)
        );
        assert_eq!(fs::read(dir.join(MANIFEST_FILE)).unwrap(), manifest_before);
        assert_eq!(fs::read(dir.join(WAL_FILE)).ok(), wal_before);

        // Matching token recovers in memory; mutating 1 byte of a closed chunk invalidates token.
        let recovered = recover_partial_in_memory(&dir, &lib_root, &preview.preview_token).unwrap();
        assert_eq!(recovered.manifest.state, SessionState::Stopped);
        let closed_mic = chunk_path(&dir, Track::Mic, 0);
        let mut closed_bytes = fs::read(&closed_mic).unwrap();
        let orig_byte = closed_bytes[100];
        closed_bytes[100] ^= 0x01;
        fs::write(&closed_mic, &closed_bytes).unwrap();
        assert_eq!(
            recover_partial_in_memory(&dir, &lib_root, &preview.preview_token)
                .unwrap_err()
                .code(),
            broscribe_core::confirmation::CHANGED_CODE
        );
        closed_bytes[100] = orig_byte;
        fs::write(&closed_mic, &closed_bytes).unwrap();

        // Restoring the missing chunk invalidates the partial token with preview_changed.
        fs::rename(&sys_backup, &sys_open).unwrap();
        assert_eq!(
            recover_partial_in_memory(&dir, &lib_root, &preview.preview_token)
                .unwrap_err()
                .code(),
            broscribe_core::confirmation::CHANGED_CODE
        );

        // Without checkpoint, known_min_duration_s is None (never invented).
        let mic_open = chunk_path(&dir, Track::Mic, 1);
        let _ = fs::remove_file(
            dir.join("mic")
                .join(broscribe_core::cleanup::OPEN_CHUNK_PROOF),
        );
        fs::remove_file(&mic_open).unwrap();
        let no_cp = inspect_partial_rescue(&dir, &lib_root).unwrap();
        assert_eq!(no_cp.missing_chunks[0].known_min_duration_s, None);
    }
}
