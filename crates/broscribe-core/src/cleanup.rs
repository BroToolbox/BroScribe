//! Inspection and outcome types every deletion, discard, retention and
//! repair path uses (design.md, "Deletion and cleanup invariants").
//!
//! Cleanup code never asks "is it there?" with a question that answers
//! `false` when it could not look: `Path::exists`, `is_file`, `.ok()` or
//! a `read_dir` error read as an empty folder all turn "permission denied"
//! into "nothing to do", and the work is forgotten. The helpers here tell
//! *absent* (the only answer that may let work end) from *could not look*
//! (an error). The caller then either propagates it before anything is
//! committed (nothing changed, the user can try again) or records it in
//! [`Outstanding`], which keeps the marker or intent that remembers the
//! work.
//!
//! [`Outstanding`] is the only way a cleanup pass reports how it ended. It
//! reads as finished exactly when no reason was recorded, and
//! [`Outstanding::finally`] runs the step that forgets the work (removing a
//! marker or an intent) only then.
//!
//! Every ownership and holder decision of a cleanup is made here too, never
//! by the caller: whose a job is ([`job_owner`]), whose a meeting is for a
//! discard ([`meeting_owner`]) and whether a job's holder may still write
//! into its folder ([`Holder`]). Callers read the answers; the source check
//! ([`unchecked_inspections`]) fails a cleanup path that compares
//! identifiers or lease times itself.

use std::fmt::{self, Display};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, TimeDelta};

use crate::process::ProcessProbe;
use crate::queue::{self, JobId, Lease, Queue};
use crate::schema::{Meeting, Source};
use crate::{Error, MeetingId, Result};

mod removal;
pub(crate) use removal::copy_exclusive;
pub const OPEN_CHUNK_PROOF: &str = ".open-checkpoint";
pub use removal::CAPTURE_METADATA;

pub fn journal_proof_path(path: &Path) -> PathBuf {
    path.with_file_name(format!(
        ".{}.mark",
        path.file_name().unwrap_or_default().to_string_lossy()
    ))
}

/// A journal metadata file's proof: its content mark, bound to the capture
/// whose manifest sits beside it, so a file and proof copied from another
/// journal never verify here.
#[derive(serde::Serialize, serde::Deserialize)]
struct JournalProof {
    mark: crate::ledger::Mark,
    capture: crate::ledger::Mark,
}

pub fn journal_metadata_mark(path: &Path) -> Option<crate::ledger::Mark> {
    let proof = journal_proof_path(path);
    regular_file(&proof).ok().filter(|regular| *regular)?;
    crate::fsutil::read_json::<JournalProof>(&proof)
        .ok()
        .map(|proof| proof.mark)
}

/// Returns `path`'s recorded proof mark only when `proof` holds its canonical
/// serialized bytes and `path` still matches that mark.
pub fn verified_journal_metadata_mark(path: &Path) -> Option<crate::ledger::Mark> {
    let mark = journal_metadata_mark(path)?;
    if !mark.is_full_content() {
        return None;
    }
    let proof = journal_proof_path(path);
    let expected_proof = journal_proof_mark(&proof, &mark).ok()?;
    if !expected_proof.matches_file(&proof).unwrap_or(false) {
        return None;
    }
    mark.matches_file(path).unwrap_or(false).then_some(mark)
}

/// The bytes of proof file `proof` recording `mark` for this journal's capture.
fn journal_proof_bytes(proof: &Path, mark: &crate::ledger::Mark) -> Result<Vec<u8>> {
    let dir = proof
        .parent()
        .ok_or_else(|| Error::InvalidInput("journal metadata outside a journal".into()))?;
    let mut capture = crate::ledger::capture_mark(dir)?;
    // Session and start name the capture; proofs on disk leave out its library.
    if let crate::ledger::Mark::Capture { library, .. } = &mut capture {
        *library = None;
    }
    crate::fsutil::json_bytes(
        proof,
        &JournalProof {
            mark: mark.clone(),
            capture,
        },
    )
}

/// The mark of proof file `proof` holding exactly `mark` for this capture.
pub fn journal_proof_mark(proof: &Path, mark: &crate::ledger::Mark) -> Result<crate::ledger::Mark> {
    Ok(crate::ledger::full_bytes_mark(&journal_proof_bytes(
        proof, mark,
    )?))
}

/// Checks that `path`'s `.mark` proof file is absent (when `expected` is `None`)
/// or still holds the exact serialized bytes of `expected`.
pub fn check_journal_metadata_proof(
    path: &Path,
    expected: Option<&crate::ledger::Mark>,
) -> Result<()> {
    let proof = journal_proof_path(path);
    let expected_proof = expected
        .map(|prev| journal_proof_mark(&proof, prev))
        .transpose()?;
    crate::ledger::check_file_write(&proof, expected_proof.as_ref())?;
    Ok(())
}

/// Creates `path` and its `.mark` proof exclusively when `expected` is `None`,
/// or replaces both only while `path` and its proof still match `expected`.
pub fn write_journal_metadata_checked(
    path: &Path,
    value: &impl serde::Serialize,
    expected: Option<&crate::ledger::Mark>,
) -> Result<crate::ledger::Mark> {
    let bytes = crate::fsutil::json_bytes(path, value)?;
    let next = crate::ledger::full_bytes_mark(&bytes);
    check_journal_metadata_proof(path, expected)?;
    crate::fsutil::write_atomic_checked_with_mode(path, &bytes, Some(0o600), || {
        crate::ledger::check_file_write(path, expected)
    })?;
    record_journal_metadata_mark_checked(path, expected, &next)?;
    Ok(next)
}

pub fn write_journal_metadata(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    let expected = if present(path)? {
        let Some(prev) = journal_metadata_mark(path) else {
            return Err(crate::ledger::write_conflict(path));
        };
        Some(prev)
    } else {
        None
    };
    write_journal_metadata_checked(path, value, expected.as_ref())?;
    Ok(())
}

pub fn record_journal_metadata_mark_checked(
    path: &Path,
    previous: Option<&crate::ledger::Mark>,
    mark: &crate::ledger::Mark,
) -> Result<()> {
    let proof = journal_proof_path(path);
    let expected_proof = previous
        .map(|prev| journal_proof_mark(&proof, prev))
        .transpose()?;
    let bytes = journal_proof_bytes(&proof, mark)?;
    crate::fsutil::write_atomic_checked(&proof, &bytes, || {
        crate::ledger::check_file_write(&proof, expected_proof.as_ref())
    })
}
pub use removal::{
    ADVICE, CaptureFiles, DISCARD_CONFIRM_ADVICE, DISMISS_ONLY, Doubt, FileIdentity, FileVersion,
    LEGACY_AUDIO_LEFT_MESSAGE, LEGACY_MEETING_LEDGER_ADVICE, LEGACY_RECORDING_LEDGER_ADVICE, Left,
    LeftItem, MEETING_LEDGER_ADVICE, OTHER_PROFILE, OpenPlaybackCache, PENDING, PENDING_FILE,
    PendingEntry, PendingItem, PreparedFile, RECORDING_LEDGER_ADVICE, RESTORE_LEDGER_ADVICE,
    Removal, Removed, StoreRoot, Target, clear_pending, dismiss, dismiss_foreign, file_identity,
    pending_entries, pending_entry, put_pending, put_pending_batch, remove,
    remove_reporting_progress,
};
pub(crate) use removal::{
    DiscardStatusMap, discard_dismissals, discard_status, discard_status_map, dismissed_at,
    dismissed_legacy_meetings, preserve_discard_history, remove_prepared, retire_manually_removed,
    retire_unidentified_discard,
};
#[doc(hidden)]
#[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
pub use removal::{
    clear_pending_visits_count, read_pending_count, reset_pending_counters, write_pending_count,
};
#[cfg(test)]
pub(crate) use removal::{hash_reads, reset_hash_reads};

/// Refused before anything changed: something the operation may own could
/// not be read, so what it would have to delete is unknown.
pub const CANNOT_INSPECT: &str = "cannot_inspect";

/// A removal could not persist its request before touching any files.
pub const RECOVERY_UNWRITABLE: &str = "cleanup_recovery_unwritable";

/// A removal could not persist its request after attempting the unlinks.
pub const RECOVERY_PROGRESS_UNWRITABLE: &str = "cleanup_progress_unwritable";

/// The [`CANNOT_INSPECT`] refusal for `what` (identifiers only), keeping
/// the underlying error's text.
pub fn cannot_inspect(what: impl Display, cause: impl Display) -> Error {
    Error::Service {
        code: CANNOT_INSPECT,
        message: format!(
            "{what} could not be read ({cause}); nothing was changed. Fix access to it and \
             try again."
        ),
    }
}

/// What could not be shown to be the target's own: an error naming `path`,
/// which a removal plan reads as an item whose owner is unknown
/// ([`Removal::failed`]).
pub fn unproven(path: &Path, detail: impl Display) -> Error {
    Error::io_at(
        path,
        std::io::Error::new(ErrorKind::InvalidData, detail.to_string()),
    )
}

thread_local! {
    /// How deeply this thread holds the cleanup fence ([`fenced`]): a
    /// cleanup's own nested steps (and a claim it makes itself) do not wait
    /// for the fence they already hold.
    static FENCE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The cleanup fence held by this thread ([`fenced`], [`claim_fence`]).
pub struct FenceGuard {
    _lock: Option<crate::lock::LockGuard>,
}

impl Drop for FenceGuard {
    fn drop(&mut self) {
        FENCE_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

fn hold_fence(root: &Path, wait: std::time::Duration) -> Result<FenceGuard> {
    let held = FENCE_DEPTH.with(std::cell::Cell::get) > 0;
    let lock = if held {
        None
    } else {
        Some(crate::lock::CleanupFence::acquire(root, wait)?)
    };
    FENCE_DEPTH.with(|depth| depth.set(depth.get() + 1));
    Ok(FenceGuard { _lock: lock })
}

/// Runs a cleanup's plan and commit (`f`) under the cleanup fence of the
/// library at `root` ([`crate::lock::CleanupFence`]): no queue claim can
/// pass between the plan and the last unlink of its commit, so what the
/// plan decided about the jobs that may read the recording stays true
/// until the commit ends (R19A-1). [`decide`] refuses to plan outside it.
/// Call it inside the library write lock (lock order library → fence →
/// queue).
pub fn fenced<T>(root: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let _fence = hold_fence(root, crate::lock::QueueLock::DEFAULT_WAIT * 5)?;
    f()
}

/// The fence a queue claim takes before the queue lock: it waits while a
/// cleanup plans or commits ([`fenced`]).
pub(crate) fn claim_fence(root: &Path) -> Result<FenceGuard> {
    hold_fence(root, crate::lock::CleanupFence::CLAIM_WAIT)
}

/// Whether this thread holds the cleanup fence.
pub fn fence_held() -> bool {
    FENCE_DEPTH.with(std::cell::Cell::get) > 0
}

/// Whether `path` is a recording that can be played: a regular file, or a
/// symlink to one, that opens. `false` when nothing is there, a symlink
/// dangles or it is anything else (a folder, a named pipe, a socket, a
/// device): such a path is never opened, so a pipe cannot block the caller
/// (R20A-9). Any other failure to look is an error.
pub fn openable_file(path: &Path) -> Result<bool> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Error::io_at(path, e)),
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Never wait on a special file swapped in after the check.
        options.custom_flags(libc::O_NONBLOCK);
    }
    match options.open(path) {
        Ok(file) => file
            .metadata()
            .map(|meta| meta.is_file())
            .map_err(|e| Error::io_at(path, e)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

/// Every place a recording-derived file is written (design.md, "Deletion
/// and cleanup invariants", 6): the one list a recording's removal plans
/// from. Retention's plan matches on it exhaustively, so a new variant
/// cannot be added without deciding how a deletion covers it, and the
/// source check [`unlisted_recording_writers`] fails a production line that
/// writes recording audio without being listed here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingLocation {
    /// The owned recording in the meeting folder.
    MeetingFolder,
    /// Playback caches named by the recording's SHA-256 under the cache
    /// folder's [`crate::retention::PLAYBACK_CACHE_DIR`].
    PlaybackCache,
    /// Staged `audio.*` copies (and their partial or temporary writes) in a
    /// queue job folder.
    StagedCopy,
    /// Speaker-hint checkpoints (`hints.json` and its interrupted writes)
    /// in a queue job folder: voice vectors of the recording.
    HintCheckpoint,
    /// Job folders whose record is gone, derived from the meeting's keys.
    UnrecordedFolder,
    /// Job folders whose record cannot be read.
    UnreadableFolder,
    /// Audio a record attempt placed in a meeting folder it never
    /// published (a discard removes it).
    UnpublishedOutput,
    /// The recording journal of a capture (a discard removes it whole).
    Journal,
    /// Kept enrollment readings (`people/*/enrollment/*.wav`).
    EnrollmentReading,
}

/// A recording-derived location with the production code that writes into
/// it and the code that inventories it for a removal.
pub struct ListedLocation {
    pub location: RecordingLocation,
    /// `(workspace file, function)` regions of production code that write
    /// recording audio there, or that find it for a removal plan.
    pub regions: &'static [(&'static str, &'static str)],
}

/// [`RecordingLocation`] with its regions. Three more kinds of audio are
/// listed so the source check knows them, and are no meeting recording to
/// remove: short-lived checks (a microphone level check, a setup trial, a
/// helper sample, each in a private temporary folder), a clip the person
/// exported to a file they chose, and the person's own original that move
/// recovery puts back where it was.
pub const RECORDING_LOCATIONS: &[ListedLocation] = &[
    ListedLocation {
        location: RecordingLocation::MeetingFolder,
        regions: &[
            ("broscribe-pipeline/src/record.rs", "fn publish_pass("),
            // A sealed stage published as the meeting's recording.
            ("broscribe-pipeline/src/import.rs", "pub(crate) fn publish("),
            ("broscribe-pipeline/src/import.rs", "fn prepare_audio("),
        ],
    },
    ListedLocation {
        location: RecordingLocation::PlaybackCache,
        regions: &[
            (
                "broscribe-core/src/ops/recording.rs",
                "pub fn playback_cache_path(",
            ),
            (
                "broscribe-core/src/ops/recording.rs",
                "fn find_playback_cache<",
            ),
            (
                "broscribe-core/src/ops/recording.rs",
                "pub fn playback_cache_candidate(",
            ),
            ("broscribe-pipeline/src/worker.rs", "fn playback_job("),
            (
                "broscribe-pipeline/src/worker.rs",
                "fn playback_job_with_publication(",
            ),
            // Found for a removal through the ledgers that list them.
            ("broscribe-core/src/ledger/plan.rs", "pub fn plan_owner("),
            // Copies missing ledger proof appear only in the report.
            (
                "broscribe-core/src/lifecycle.rs",
                "fn report_unlisted_playback(",
            ),
            (
                "broscribe-core/src/lifecycle.rs",
                "pub fn foreign_playback_cache(",
            ),
            ("broscribe-integrations/src/forget.rs", "fn playback_dir("),
            // Retention also names and rechecks the shared folder as a pending target.
            (
                "broscribe-pipeline/src/retention.rs",
                "fn playback_cache_readable(",
            ),
        ],
    },
    ListedLocation {
        location: RecordingLocation::StagedCopy,
        regions: &[
            (
                "broscribe-pipeline/src/import.rs",
                "pub(crate) fn staged_audio_path(",
            ),
            (
                "broscribe-pipeline/src/import.rs",
                "pub(crate) fn stage_audio(",
            ),
            // An encoder's private output made the stage.
            ("broscribe-pipeline/src/import.rs", "fn stage_from("),
            ("broscribe-pipeline/src/import.rs", "fn stage_move("),
        ],
    },
    ListedLocation {
        location: RecordingLocation::HintCheckpoint,
        regions: &[],
    },
    ListedLocation {
        location: RecordingLocation::UnrecordedFolder,
        regions: &[],
    },
    ListedLocation {
        location: RecordingLocation::UnreadableFolder,
        regions: &[],
    },
    ListedLocation {
        location: RecordingLocation::UnpublishedOutput,
        regions: &[
            ("broscribe-pipeline/src/record.rs", "fn publish_pass("),
            ("broscribe-core/src/ledger/plan.rs", "pub fn plan_owner("),
        ],
    },
    ListedLocation {
        location: RecordingLocation::Journal,
        regions: &[
            // The capture's PCM chunks: named, written, closed, recovered
            // and read.
            ("broscribe-capture/src/journal.rs", "pub fn chunk_path("),
            ("broscribe-capture/src/journal.rs", "pub fn append("),
            ("broscribe-capture/src/journal.rs", "fn open_chunk("),
            ("broscribe-capture/src/journal.rs", "fn close("),
            ("broscribe-capture/src/journal.rs", "fn recover_manifest("),
            ("broscribe-capture/src/journal.rs", "pub fn read_chunk("),
            (
                "broscribe-capture/src/journal.rs",
                "pub fn read_chunk_into(",
            ),
            // Final processing checks the marked path before planning its timelines.
            (
                "broscribe-pipeline/src/record.rs",
                "if let Some(mark) = &chunk.mark {",
            ),
            ("broscribe-capture/src/journal.rs", "pub fn remove("),
            (
                "broscribe-capture/src/journal.rs",
                "pub fn clean_offline_files(",
            ),
            // Found for a removal: the session's folder, whole, as its
            // ledger lists it.
            ("broscribe-core/src/ledger/plan.rs", "pub fn plan_owner("),
        ],
    },
    ListedLocation {
        location: RecordingLocation::EnrollmentReading,
        regions: &[("broscribe-cli/src/cmd/voice.rs", "fn enroll_passage(")],
    },
];

/// Audio that is no meeting recording ([`RECORDING_LOCATIONS`]).
pub const NOT_A_MEETING_RECORDING: &[(&str, &str)] = &[
    ("broscribe-cli/src/cmd/voice.rs", "pub(super) fn setup_try("),
    ("broscribe-cli/src/cmd/audio_check.rs", "fn measure("),
    ("broscribe-cli/src/cmd/timeline.rs", "fn write_clip("),
    ("broscribed/src/audio_check.rs", "pub(crate) fn write_wav("),
    ("broscribed/src/dictation.rs", "fn send_audio("),
    (
        "broscribed/src/audio_check.rs",
        "impl AudioCheck for DeviceAudioCheck {",
    ),
    // The encoders themselves: each caller is checked where it writes.
    ("broscribe-pipeline/src/worker.rs", "pub fn wav_16k_bytes("),
    ("broscribe-pipeline/src/worker.rs", "pub fn write_wav_16k("),
    ("broscribe-pipeline/src/audio.rs", "pub fn playback_clip("),
    ("broscribed/src/sample.rs", "fn publish("),
    ("broscribe-pipeline/src/import.rs", "fn restore_staged("),
    ("broscribe-pipeline/src/import.rs", "fn copy_back("),
    // Publishes metadata and rendered text to the caller's checked path.
    ("broscribe-core/src/fsutil.rs", "fn replace("),
    // Only checks where a ledger entry may point; writes nothing.
    ("broscribe-core/src/ledger.rs", "fn accepts("),
];

/// Calls and names that write or place recording audio.
const RECORDING_WRITES: &[&str] = &[
    "PLAYBACK_CACHE_DIR",
    "chunk_path(",
    "JobArtifact::audio_path(",
    "fs::copy(",
    "hard_link(",
    "write_wav(",
    "write_wav_16k(",
    "wav_16k_bytes(",
    "playback_clip(",
    "WavWriter::",
];

/// Production lines of `source` (outside every `#[cfg(test)]` item: a test
/// module, a test-only function or `thread_local!`, wherever it is in the
/// file), as a mask over its lines. A scan that stopped at the first
/// test-only attribute would miss production code after it (R19A-4).
#[doc(hidden)]
pub fn production_lines(source: &str) -> Vec<bool> {
    let lines: Vec<&str> = source.lines().collect();
    let mut production = vec![true; lines.len()];
    let mut n = 0;
    while n < lines.len() {
        let trimmed = lines[n].trim();
        if trimmed != "#[cfg(test)]" {
            n += 1;
            continue;
        }
        let indent = &lines[n][..lines[n].len() - lines[n].trim_start().len()];
        let close = format!("{indent}}}");
        let start = n;
        let mut item = n + 1;
        while item < lines.len() && lines[item].trim_start().starts_with("#[") {
            item += 1;
        }
        let end = if item >= lines.len() {
            lines.len()
        } else if lines[item].trim_end().ends_with([';', ',']) {
            item + 1
        } else {
            lines[item..]
                .iter()
                .position(|l| *l == close || l.starts_with(&format!("{close};")))
                .map_or(lines.len(), |k| item + k + 1)
        };
        production[start..end].fill(false);
        n = end;
    }
    production
}

/// The source check of the recording-location list: the lines of `source`
/// (workspace path `file`) outside `#[cfg(test)]` items that write
/// recording audio ([`RECORDING_WRITES`]) outside every writer region
/// [`RECORDING_LOCATIONS`] lists for that file, or a `use`/`const` line.
/// `regions_not_found` gets every listed writer region that is gone, so a
/// rename cannot switch the check off.
#[doc(hidden)]
pub fn unlisted_recording_writers(file: &str, source: &str) -> Vec<String> {
    let lines: Vec<&str> = source.lines().collect();
    let production = production_lines(source);
    let mut listed = vec![false; lines.len()];
    let mut found = Vec::new();
    for (path, name) in RECORDING_LOCATIONS
        .iter()
        .flat_map(|l| l.regions.iter())
        .chain(NOT_A_MEETING_RECORDING)
        .filter(|(path, _)| *path == file)
    {
        let Some(start) = (0..lines.len()).position(|n| production[n] && lines[n].contains(name))
        else {
            found.push(format!("{path}: listed writer {name:?} not found"));
            continue;
        };
        let indent = &lines[start][..lines[start].len() - lines[start].trim_start().len()];
        let close = format!("{indent}}}");
        let stop = lines[start..]
            .iter()
            .position(|l| *l == close)
            .map_or(lines.len(), |k| start + k + 1);
        listed[start..stop].fill(true);
    }
    let mut in_use = false;
    for (n, line) in lines.iter().enumerate() {
        let code = without_strings(line.split("//").next().unwrap_or(""));
        // An import names a writer without writing (it may span lines).
        let starts_use = ["use ", "pub use ", "pub(crate) use "]
            .iter()
            .any(|p| code.trim_start().starts_with(p));
        let constant = ["const ", "pub const ", "pub(crate) const "]
            .iter()
            .any(|p| code.trim_start().starts_with(p));
        let declaration = starts_use || in_use || constant;
        in_use = (starts_use || in_use) && !code.contains(';');
        if !production[n] || listed[n] || declaration {
            continue;
        }
        let code = code.as_str();
        for call in RECORDING_WRITES {
            if code.contains(call) {
                found.push(format!(
                    "{file}:{}: {call} writes recording audio in a place \
                     cleanup::RECORDING_LOCATIONS does not list: {line:?}",
                    n + 1
                ));
            }
        }
    }
    found
}

/// `code` with the contents of its string literals left out: a list of the
/// writers' names is no writer.
fn without_strings(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut quoted = false;
    let mut escaped = false;
    for c in code.chars() {
        if quoted {
            match (escaped, c) {
                (false, '\\') => escaped = true,
                (false, '"') => {
                    quoted = false;
                    out.push(c);
                }
                _ => escaped = false,
            }
        } else {
            quoted = c == '"';
            out.push(c);
        }
    }
    out
}

/// Every entry of `dir`. A missing `dir` has none; any other failure, to
/// open the folder or to read one of its entries, is an error, never a
/// shorter list.
pub fn entries(dir: &Path) -> Result<Vec<fs::DirEntry>> {
    io_entries(dir).map_err(|e| Error::io_at(dir, e))
}

/// [`entries`] with the operating system's error, for reports that name
/// its kind (`permission denied`).
pub fn io_entries(dir: &Path) -> std::io::Result<Vec<fs::DirEntry>> {
    match fs::read_dir(dir) {
        Ok(iter) => iter.collect(),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Whether `path` exists (a dangling symlink counts: it is something to
/// remove). `false` only when the file system says it is not there; any
/// other failure to look is an error.
pub fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

/// Whether `path` is a regular file (not following a symlink); `false`
/// when it does not exist or is something else, an error when it cannot be
/// looked at.
pub fn regular_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_file()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

/// [`Path::is_file`] (following symlinks) that tells *not a file* from
/// *could not look*: `false` when nothing is there (a dangling symlink
/// included) or it is something else, an error when it cannot be looked
/// at.
pub fn is_file(path: &Path) -> Result<bool> {
    match fs::metadata(path) {
        Ok(meta) => Ok(meta.is_file()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

/// [`Path::is_dir`] (following symlinks), with a failure to look as an
/// error ([`is_file`]).
pub fn is_dir(path: &Path) -> Result<bool> {
    match fs::metadata(path) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

/// [`present`] for a check that guards something: a path that cannot be
/// looked at counts as present (an intent or marker that may exist still
/// fences, a file that may be the user's only copy is kept).
pub fn present_or_unknown(path: &Path) -> bool {
    present(path).unwrap_or(true)
}

/// Identity for deduplicating path aliases. An unresolvable path still
/// needs its normal inspection, so it keeps its original spelling.
pub(crate) fn path_identity(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

pub(crate) fn journal_in_profile(journal: &Path, root: &Path) -> bool {
    crate::fsutil::stable_path(journal).parent() == Some(crate::fsutil::stable_path(root).as_path())
}

/// Resolve an existing path, distinguishing a missing file from an unreadable one.
pub fn canonical_if_present(path: &Path) -> Result<Option<PathBuf>> {
    match path.canonicalize() {
        Ok(path) => Ok(Some(path)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Error::io_at(path, error)),
    }
}

/// The bytes of `path`; `None` only when it does not exist.
pub fn read_if_present(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

/// Retire the verified intent before its publication fence. A failed
/// unlink leaves enough evidence for the next maintenance pass.
pub(crate) fn retire_discard_markers(
    root: &Path,
    paths: [PathBuf; 2],
    still_matches: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    let Some(store) = StoreRoot::open(root)? else {
        return still_matches();
    };
    let mut markers = Vec::new();
    for path in paths {
        match store.check(&path, fs::Metadata::is_file) {
            Ok(Some(checked)) => markers.push((path, crate::ledger::file_mark(&checked)?)),
            Ok(None) => {}
            Err((path, why)) => return Err(unproven(&path, why.words())),
        }
    }
    if !still_matches()? {
        return Ok(false);
    }
    for (path, mark) in markers {
        store.remove_file(&path, &mark)?;
    }
    Ok(true)
}

/// Removes file (or symlink) `path`; `false` when it was already gone.
pub fn remove_file(path: &Path) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

/// Removes folder `path` and everything in it; `false` when it was already
/// gone.
pub fn remove_tree(path: &Path) -> Result<bool> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io_at(path, e)),
    }
}

/// Whose something is (a job record, a meeting file, a folder) as far as a
/// cleanup can tell from what it could read of it: the one answer every
/// ownership question in a deletion, discard or retention asks
/// (design.md, "Deletion and cleanup invariants", 2).
///
/// It is built only by [`Ownership::from_evidence`] and read only through
/// [`Ownership::may_be_mine`] and [`Ownership::whose`]: only positive evidence
/// naming something else lets a cleanup leave a thing out, and "could not
/// tell" is handled like "mine" (refuse before the commit, or keep the
/// marker or intent). Nothing outside this module names a variant
/// (`lifecycle/tests.rs` checks the sources), so no caller can turn
/// "unknown" into "not mine".
#[must_use = "an ownership answer that is not read decides nothing"]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ownership {
    /// The evidence names the target.
    Mine,
    /// The evidence names something, and never the target.
    Another,
    /// The evidence names nothing: it may be the target's.
    Unknown,
}

impl Ownership {
    /// The rule: `Mine` when the evidence names the target; `Another`
    /// only when it names something (`names_something`) and not the target;
    /// `Unknown` when it names nothing at all.
    pub fn from_evidence(names_target: bool, names_something: bool) -> Self {
        if names_target {
            Self::Mine
        } else if names_something {
            Self::Another
        } else {
            Self::Unknown
        }
    }

    /// Whether the target's cleanup must count it: anything but positive
    /// evidence of another owner.
    pub fn may_be_mine(self) -> bool {
        self != Self::Another
    }

    /// Whether the evidence names the target itself: for what a report
    /// lists, never to leave something out (use [`Self::may_be_mine`]).
    pub fn names_target(self) -> bool {
        self == Self::Mine
    }

    /// `it belongs to <what>` or `whether it belongs to <what> cannot be
    /// told`, for a refusal's message.
    pub fn whose(self, what: impl Display) -> String {
        match self {
            Self::Mine => format!("it belongs to {what}"),
            Self::Another => format!("it belongs to something other than {what}"),
            Self::Unknown => format!("whether it belongs to {what} cannot be told"),
        }
    }
}

/// What a deletion, discard or retention pass cleans up for: one meeting
/// (with its recording session, recording hashes and manifest source ID)
/// or one recording session.
#[derive(Clone, Copy, Debug)]
pub enum CleanupTarget<'a> {
    Meeting(&'a Meeting),
    Session(&'a str),
}

impl fmt::Display for CleanupTarget<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Meeting(m) => write!(f, "meeting {}", m.id),
            Self::Session(s) => write!(f, "recording {s}"),
        }
    }
}

impl CleanupTarget<'_> {
    /// The recording session the target is or belongs to: only a meeting
    /// recorded by BroScribe has one ([`recording_session`]).
    /// An imported meeting's source ID lives in the manifest's namespace,
    /// whatever it looks like (`recording:…` included).
    pub(crate) fn session(&self) -> Option<&str> {
        match self {
            Self::Meeting(m) => recording_session(m),
            Self::Session(s) => Some(s),
        }
    }

    /// The manifest source ID of an imported meeting (the key its manifest
    /// job has); `None` for a recording, whose source ID is its session.
    fn manifest_source(&self) -> Option<&str> {
        match self {
            Self::Meeting(m) if m.source == Source::Import => {
                m.source_id.as_deref().filter(|s| !s.is_empty())
            }
            _ => None,
        }
    }

    /// The jobs whose folders hold work of the target whatever their
    /// records say, derived from the target's own keys the way their jobs
    /// are keyed ([`JobId::for_key`]): import and playback jobs, an
    /// unambiguous manifest source ID, the meeting's reprocess, enrichment
    /// and search jobs, and its session's final record job. A manifest hash
    /// key could also be another entry's external ID. Sorted.
    pub fn derived_job_ids(&self) -> Vec<JobId> {
        let mut ids = Vec::new();
        if let Self::Meeting(m) = self {
            let id = m.id.as_str();
            for kind in [
                queue::REPROCESS_KIND,
                queue::ENRICH_KIND,
                queue::VECTORS_KIND,
            ] {
                ids.push(JobId::for_key(kind, id));
            }
            for sha in recording_hashes(m) {
                ids.extend(queue::IMPORT_KINDS.map(|kind| JobId::for_key(kind, sha)));
                ids.push(JobId::for_key(
                    queue::PLAYBACK_KIND,
                    &crate::ops::playback_cache_key(&m.id, sha),
                ));
            }
            if let Some(source) = self.manifest_source().filter(|s| !is_sha256(s)) {
                ids.push(JobId::for_key(queue::MANIFEST_KIND, source));
            }
        }
        if let Some(session) = self.session() {
            ids.push(JobId::for_key(queue::RECORD_FINAL_KIND, session));
        }
        ids.sort();
        ids.dedup();
        ids
    }
}

/// The meeting ID a record job reserved before publishing anything.
pub fn read_recorded_meeting_id(path: &Path) -> Result<Option<MeetingId>> {
    read_artifact(path)?
        .map(|bytes| {
            let text = std::str::from_utf8(&bytes).map_err(|e| Error::Schema(e.to_string()))?;
            MeetingId::parse(text.trim())
        })
        .transpose()
}

fn read_artifact(path: &Path) -> Result<Option<Vec<u8>>> {
    if !regular_file(path)? {
        return if present(path)? {
            Err(Error::Schema(format!(
                "{} is not a regular file",
                path.display()
            )))
        } else {
            Ok(None)
        };
    }
    read_if_present(path)
}

/// The recording session a meeting was published from: only a meeting
/// BroScribe recorded has one (`source` is a recording and its source ID is
/// `recording:<valid session ID>`). An imported meeting has none, whatever
/// its source ID looks like: that is its manifest entry's, in the
/// manifest's namespace.
pub fn recording_session(meeting: &Meeting) -> Option<&str> {
    if meeting.source != Source::Recording {
        return None;
    }
    meeting
        .source_id
        .as_deref()?
        .strip_prefix("recording:")
        .filter(|s| crate::lifecycle::is_session_id(s))
}

pub(crate) fn is_sha256(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Every non-empty recording hash of `meeting`: its recording, the source it
/// was extracted from and its sources.
fn recording_hashes(meeting: &Meeting) -> Vec<&str> {
    let Some(r) = &meeting.recording else {
        return Vec::new();
    };
    std::iter::once(r.sha256.as_str())
        .chain(r.source_sha256.as_deref())
        .chain(r.sources.iter().map(|s| s.sha256.as_str()))
        .filter(|h| !h.is_empty())
        .collect()
}

/// Files written in a queue work folder, including an interrupted atomic
/// write of any one of these files. Unknown payloads are held for inspection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobArtifact {
    Record,
    Audio,
    Hints,
    MeetingId,
    Move,
    MoveConflict,
}

impl JobArtifact {
    pub const HINTS_FILE: &str = "hints.json";
    pub const MEETING_ID_FILE: &str = "meeting-id";
    const AUDIO_PREFIX: &str = "audio.";

    pub fn classify(name: &str) -> Option<Self> {
        let target = crate::fsutil::atomic_temp_target(name).map_or(name, |(target, _)| target);
        match target {
            queue::JOB_JSON => Some(Self::Record),
            Self::HINTS_FILE => Some(Self::Hints),
            Self::MEETING_ID_FILE => Some(Self::MeetingId),
            queue::MOVE_JOURNAL => Some(Self::Move),
            queue::MOVE_CONFLICT => Some(Self::MoveConflict),
            name if name.starts_with(Self::AUDIO_PREFIX) => Some(Self::Audio),
            _ => None,
        }
    }

    /// The staged audio is private to the attempt. Its partial copy uses
    /// the same name with an extra `.part` suffix.
    pub fn audio_path(dir: &Path, token: &str, extension: &str) -> PathBuf {
        dir.join(format!("{}{token}.{extension}", Self::AUDIO_PREFIX))
    }
}

/// Whose job `kind`/`key`/`input` is for a cleanup of `target`: the one
/// ownership rule for job records, readable or not (design.md, "Deletion
/// and cleanup invariants", 2).
///
/// Its kind and key come first: they give back the job's folder ID
/// ([`JobId::for_key`]), so they hold even when the rest of a record is lost
/// (a record job is keyed by its session, an import by its recording hash,
/// a summary by its meeting). Its input's `session_id`, `meeting_id`,
/// `sha256` and `source_id` add to them. The job is the target's (`Mine`)
/// when any of them is the target's. It is another's only when it names
/// something on an identifier the target has too, so the difference
/// decides: a meeting always has an ID, its recording hashes and whether
/// it is a recording (and of which session); a manifest source ID decides
/// only against an imported meeting that has one, since a manifest entry
/// may take over an existing meeting by its audio before that meeting has
/// a source ID. A manifest key the record no longer says is a source ID or
/// a hash cannot authorize changing the job. For a recording session only record
/// jobs can be its own: any other kind, and a job naming anything else, is
/// another's (a provisional meeting's own jobs are its deletion's). A kind
/// that works on a voice model names no meeting or session (positively).
pub fn job_owner(
    kind: &str,
    key: &str,
    input: &serde_json::Value,
    target: &CleanupTarget<'_>,
) -> Ownership {
    let named = Named::of(kind, key, input);
    Ownership::from_evidence(
        named.names(target),
        !named.ambiguous_manifest_match(target) && named.names_another(target),
    )
}

/// What a job's record names as the things it works on ([`job_owner`]).
#[derive(Default)]
struct Named<'a> {
    sessions: Vec<&'a str>,
    meetings: Vec<&'a str>,
    hashes: Vec<&'a str>,
    /// Manifest source IDs (the manifest's namespace, never a session).
    source_ids: Vec<&'a str>,
    /// A legacy manifest key without the input that distinguishes its
    /// source ID from its audio hash. No other key namespace uses this.
    manifest_key: Option<&'a str>,
    /// The kind works on something that is no meeting or session.
    elsewhere: bool,
    /// The kind is one this build knows and is no record job: it never
    /// works on a recording session itself.
    no_session: bool,
}

impl<'a> Named<'a> {
    fn of(kind: &str, key: &'a str, input: &'a serde_json::Value) -> Self {
        let field = |k: &str| {
            input
                .get(k)
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let mut n = Named::default();
        let before = |sep: char| key.split(sep).next().unwrap_or(key);
        match kind {
            queue::RECORD_FINAL_KIND => n.sessions.push(key),
            queue::RECORD_PROVISIONAL_KIND => n.sessions.push(before('@')),
            k if queue::is_import_kind(k) => n.hashes.push(key),
            queue::ENRICH_KIND | queue::REPROCESS_KIND | queue::VECTORS_KIND => {
                n.meetings.push(key);
            }
            queue::TEMPLATE_KIND | queue::TRANSLATE_KIND | queue::CONFIRM_KIND => {
                n.meetings.push(before('/'));
            }
            queue::PLAYBACK_KIND => {
                let mut parts = key.split('/');
                n.meetings.extend(parts.next());
                n.hashes.extend(parts.next());
            }
            queue::MANIFEST_KIND => {
                // Keyed by the entry's source ID, or by its hash without
                // one: only the input says which.
                if field("source_id") == Some(key) {
                    n.source_ids.push(key);
                } else if field("sha256") == Some(key) {
                    n.hashes.push(key);
                } else if !key.is_empty() && field("source_id").is_none() {
                    n.manifest_key = Some(key);
                }
            }
            crate::learning::REIDENTIFY_KIND => n.elsewhere = true,
            // A new kind's raw key has no known namespace.
            _ => {}
        }
        n.no_session = queue::is_import_kind(kind)
            || matches!(
                kind,
                queue::MANIFEST_KIND
                    | queue::ENRICH_KIND
                    | queue::REPROCESS_KIND
                    | queue::VECTORS_KIND
                    | queue::TEMPLATE_KIND
                    | queue::TRANSLATE_KIND
                    | queue::CONFIRM_KIND
                    | queue::PLAYBACK_KIND
                    | crate::learning::REIDENTIFY_KIND
            );
        if !n.no_session && n.sessions.is_empty() {
            n.sessions
                .extend(field("session_id").filter(|s| crate::lifecycle::is_session_id(s)));
        }
        if !n.elsewhere {
            n.meetings
                .extend(field("meeting_id").filter(|s| MeetingId::parse(s).is_ok()));
            n.hashes.extend(field("sha256"));
            if kind == queue::MANIFEST_KIND {
                n.source_ids.extend(field("source_id"));
            }
        }
        for list in [
            &mut n.sessions,
            &mut n.meetings,
            &mut n.hashes,
            &mut n.source_ids,
        ] {
            list.retain(|s| !s.is_empty());
        }
        n
    }

    /// Whether anything it names is one of `target`'s identifiers.
    fn names(&self, target: &CleanupTarget<'_>) -> bool {
        if target.session().is_some_and(|s| self.sessions.contains(&s)) {
            return true;
        }
        let CleanupTarget::Meeting(m) = target else {
            return false;
        };
        let id = m.id.as_str();
        let hashes = recording_hashes(m);
        let source = target.manifest_source();
        self.meetings.contains(&id)
            || hashes.iter().any(|h| self.hashes.contains(h))
            || source.is_some_and(|s| self.source_ids.contains(&s))
    }

    /// Legacy manifest keys can be either an external ID or a fingerprint.
    /// If either interpretation matches, keep the job in scope for inspection.
    fn ambiguous_manifest_match(&self, target: &CleanupTarget<'_>) -> bool {
        let CleanupTarget::Meeting(meeting) = target else {
            return false;
        };
        self.manifest_key.is_some_and(|key| {
            target.manifest_source() == Some(key) || recording_hashes(meeting).contains(&key)
        })
    }

    /// Whether it names something on an identifier `target` has too: what
    /// makes "not the target" positive evidence of another owner.
    fn names_another(&self, target: &CleanupTarget<'_>) -> bool {
        let common = self.elsewhere
            || !self.sessions.is_empty()
            || !self.meetings.is_empty()
            || !self.hashes.is_empty();
        match target {
            CleanupTarget::Session(_) => common || self.no_session || !self.source_ids.is_empty(),
            CleanupTarget::Meeting(_) => {
                common || (target.manifest_source().is_some() && !self.source_ids.is_empty())
            }
        }
    }
}

/// Whose a meeting is for a discard of recording `session`, from what its
/// `meeting.json` says: `recording` is whether its `source` is a recording
/// (`None` when a damaged file no longer says), `source_id` its source ID
/// as written. The one rule for readable and damaged files alike.
///
/// A recording's source ID is always `recording:<session>`, so it is the
/// session's when it says so (and its source does not say otherwise). It is
/// another's when its source is no recording (an import, whatever its
/// manifest source ID looks like), or when its source ID names another
/// session. A missing or malformed ID with unknown provenance leaves the
/// owner unknown.
pub fn meeting_owner(recording: Option<bool>, source_id: Option<&str>, session: &str) -> Ownership {
    let source_id = source_id.filter(|s| !s.is_empty());
    let recorded = source_id
        .and_then(|s| s.strip_prefix("recording:"))
        .filter(|s| crate::lifecycle::is_session_id(s));
    let names_target = recording != Some(false) && recorded == Some(session);
    let names_another = recording == Some(false) || recorded.is_some_and(|s| s != session);
    Ownership::from_evidence(names_target, names_another)
}

/// [`meeting_owner`] for a meeting that reads.
pub fn readable_meeting_owner(meeting: &Meeting, session: &str) -> Ownership {
    meeting_owner(
        Some(meeting.source == Source::Recording),
        meeting.source_id.as_deref(),
        session,
    )
}

/// Session-independent ownership classification of a damaged `meeting.json`
/// extracted once from its raw bytes so batched lookups never re-parse bytes
/// per session while preserving exact [`damaged_meeting_owner`] semantics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DamagedMeetingOwner {
    /// Proven to belong to a non-recording import.
    Other,
    /// Proven to name one specific recording session (and thus another session
    /// for every other ID).
    Session(String),
    /// Provenance unknown; may belong to any recording session.
    Unknown,
}

/// Parses a damaged `meeting.json`'s top-level `source` and `source_id` once.
pub(crate) fn damaged_meeting_owner_fields(bytes: &[u8]) -> DamagedMeetingOwner {
    let fields = top_level_strings(bytes);
    let field = |name: &str| {
        let mut values = fields.iter().filter(|(key, _)| key == name);
        let value = values.next()?.1.as_str();
        values.all(|(_, other)| other == value).then_some(value)
    };
    let recording = match field("source") {
        Some("recording") => Some(true),
        Some("import") => Some(false),
        _ => None,
    };
    if recording == Some(false) {
        return DamagedMeetingOwner::Other;
    }
    let recorded = field("source_id")
        .filter(|s| !s.is_empty())
        .and_then(|s| s.strip_prefix("recording:"))
        .filter(|s| crate::lifecycle::is_session_id(s));
    match recorded {
        Some(session) => DamagedMeetingOwner::Session(session.to_owned()),
        None => DamagedMeetingOwner::Unknown,
    }
}

/// [`meeting_owner`] for a `meeting.json` that does not read as a meeting:
/// only its complete top-level `source` and `source_id`
/// ([`top_level_strings`]) count.
pub fn damaged_meeting_owner(bytes: &[u8], session: &str) -> Ownership {
    match damaged_meeting_owner_fields(bytes) {
        DamagedMeetingOwner::Other => Ownership::from_evidence(false, true),
        DamagedMeetingOwner::Session(ref owner) => {
            Ownership::from_evidence(owner == session, owner != session)
        }
        DamagedMeetingOwner::Unknown => Ownership::from_evidence(false, false),
    }
}

/// Whether, and how, whoever held a job may still write into its folder at
/// `at`: the one holder rule of every cleanup, decided from the job's lease
/// (design.md, "Deletion and cleanup invariants", 4). Read through
/// [`Self::running`], [`Self::may_write`] and [`Self::live`];
/// [`Queue::holder`] gives it for a job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    /// Nobody can still write into the folder: no lease, or one whose
    /// holder is gone (stale, and its process dead or silent for longer
    /// than [`Queue::REVOKED_HOLDER_GRACE`]; or revoked, so it can no longer
    /// commit, and its process gone or past the grace).
    Gone,
    /// A live process holds a fresh lease: the job is running (the claim's
    /// rule).
    Running,
    /// A fresh lease whose process is not seen alive: it may still be
    /// committing (a claim would take it over, which fences its commits).
    Committing,
    /// A live process whose lease went stale by time only, within the
    /// grace: stalled or suspended, it may still write files into the
    /// folder, which no takeover can fence.
    Stalled,
}

impl Holder {
    /// The rule. `stale_after` is [`Queue::stale_after`]: the claim
    /// timeout. Time alone never proves a folder free while its process is
    /// alive within [`Queue::REVOKED_HOLDER_GRACE`].
    pub fn of(
        lease: Option<&Lease>,
        at: DateTime<FixedOffset>,
        stale_after: TimeDelta,
        probe: &dyn ProcessProbe,
    ) -> Self {
        let Some(lease) = lease else {
            return Self::Gone;
        };
        let fresh = lease.is_fresh(at, stale_after);
        let alive = probe.is_alive(lease.pid);
        let grace = TimeDelta::from_std(Queue::REVOKED_HOLDER_GRACE).unwrap_or(TimeDelta::MAX);
        if fresh && alive {
            Self::Running
        } else if alive && lease.is_fresh(at, grace) {
            Self::Stalled
        } else if fresh && lease.token != queue::REVOKED_TOKEN {
            Self::Committing
        } else {
            Self::Gone
        }
    }

    /// Whether the job is running now: a live process holds a fresh lease.
    pub fn running(self) -> bool {
        self == Self::Running
    }

    /// When a running or stalled holder's time-based protection ends, if
    /// its lease is not renewed. Freshness includes the boundary itself.
    pub(crate) fn next_check(
        self,
        lease: &Lease,
        stale_after: TimeDelta,
    ) -> Option<DateTime<FixedOffset>> {
        let delay = match self {
            Self::Running => stale_after,
            Self::Stalled => TimeDelta::from_std(Queue::REVOKED_HOLDER_GRACE).ok()?,
            _ => return None,
        };
        lease
            .renewed_at
            .checked_add_signed(delay)?
            .checked_add_signed(TimeDelta::nanoseconds(1))
    }

    /// Whether a holder may still write into the job's folder: nothing in
    /// it may be removed in place.
    pub fn may_write(self) -> bool {
        self != Self::Gone
    }

    /// Whether a live process may still write into the job's folder: a
    /// cleanup may not take the job over to remove it
    /// ([`Queue::claim_for_cleanup`]). A takeover replaces the lease's
    /// token, which fences a holder's commits but not its file writes, so
    /// only a holder whose process is gone may be taken over.
    pub fn live(self) -> bool {
        matches!(self, Self::Running | Self::Stalled)
    }

    /// A takeover runs under the queue lock and excludes in-flight
    /// commits. The old lease may only be dropped once its holder is no
    /// longer live within grace.
    pub(crate) fn clear_after_takeover(self, lease: &mut Option<Lease>) -> bool {
        if self.live() {
            return false;
        }
        *lease = None;
        true
    }
}

/// A revocation prevents further commits and renewals while retaining the
/// PID and timestamp for the holder rule.
pub(crate) fn fence_lease(lease: &mut Option<Lease>) {
    if let Some(lease) = lease {
        lease.token = queue::REVOKED_TOKEN.into();
    }
}

/// A worker voluntarily releasing its own lease. A superseded worker has
/// no authority to release the next holder.
pub(crate) fn release_owned_lease(lease: &mut Option<Lease>, token: &str) -> bool {
    if lease.as_ref().is_some_and(|l| l.token == token) {
        *lease = None;
        return true;
    }
    false
}

/// The complete `"key": "string"` pairs at the first level of a JSON object
/// whose bytes may be cut short or damaged further in: what a torn record
/// still says for certain. Reading stops at the first byte that does not
/// continue the object (or at its end); a pair is listed only once its
/// string value is complete, and values of other types are skipped.
pub fn top_level_strings(bytes: &[u8]) -> Vec<(String, String)> {
    let ws = |mut i: usize| {
        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        i
    };
    // A complete JSON string starting at `i`: its value and the index after it.
    let string_end = |i: usize| -> Option<usize> {
        if bytes.get(i) != Some(&b'"') {
            return None;
        }
        let mut j = i + 1;
        loop {
            match bytes.get(j)? {
                b'\\' => j += 2,
                b'"' => return Some(j),
                _ => j += 1,
            }
        }
    };
    let string = |i: usize| -> Option<(String, usize)> {
        let j = string_end(i)?;
        // inspected: a parse result; a malformed string ends the reading
        let value = serde_json::from_slice::<String>(bytes.get(i..=j)?).ok()?;
        Some((value, j + 1))
    };
    // Validates a JSON string (including UTF-8 and UTF-16 surrogate pairs)
    // without allocating a `String` for unescaped strings when skipping values.
    struct ValidatedJsonStr;
    impl<'de> serde::de::Deserialize<'de> for ValidatedJsonStr {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
            struct Visitor;
            impl serde::de::Visitor<'_> for Visitor {
                type Value = ValidatedJsonStr;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a valid JSON string")
                }
                fn visit_str<E: serde::de::Error>(
                    self,
                    _v: &str,
                ) -> std::result::Result<Self::Value, E> {
                    Ok(ValidatedJsonStr)
                }
            }
            d.deserialize_str(Visitor)
        }
    }
    let skip_string = |i: usize| -> Option<usize> {
        let j = string_end(i)?;
        serde_json::from_slice::<ValidatedJsonStr>(bytes.get(i..=j)?).ok()?;
        Some(j + 1)
    };
    // The index after a complete value of another type starting at `i`.
    let other = |i: usize| -> Option<usize> {
        let mut depth = 0usize;
        let mut j = i;
        loop {
            match *bytes.get(j)? {
                b'"' => j = skip_string(j)?,
                b'{' | b'[' => {
                    depth += 1;
                    j += 1;
                }
                b'}' | b']' if depth > 0 => {
                    depth -= 1;
                    j += 1;
                    if depth == 0 {
                        return Some(j);
                    }
                }
                b',' | b'}' | b']' if depth == 0 => return Some(j),
                _ => j += 1,
            }
        }
    };
    let mut out = Vec::new();
    let mut i = ws(0);
    if bytes.get(i) != Some(&b'{') {
        return out;
    }
    i += 1;
    while let Some((key, next)) = string(ws(i)) {
        i = ws(next);
        if bytes.get(i) != Some(&b':') {
            break;
        }
        i = ws(i + 1);
        if bytes.get(i) == Some(&b'"') {
            let Some((value, next)) = string(i) else {
                break;
            };
            out.push((key, value));
            i = next;
        } else {
            let Some(next) = other(i) else {
                break;
            };
            i = next;
        }
        i = ws(i);
        if bytes.get(i) != Some(&b',') {
            break;
        }
        i += 1;
    }
    out
}

/// Identifier comparisons and Boolean helpers that decide whose something
/// is outside this module ([`job_owner`], [`meeting_owner`],
/// [`recording_session`] decide it here).
const OWNERSHIP_OUTSIDE: [&str; 9] = [
    "job_refers_to(",
    "works_on_session(",
    ".refers_to(",
    "source_id ==",
    "source_id !=",
    "source_id.as_deref() ==",
    "source_id.as_deref() !=",
    "session_id() ==",
    "strip_prefix(\"recording:\")",
];

/// Lease reads and time comparisons that decide a holder's status outside
/// this module ([`Holder`], through [`Queue::holder`], decides it here).
const HOLDER_OUTSIDE: [&str; 6] = [
    ".lease",
    "stale_after",
    "REVOKED_HOLDER_GRACE",
    ".is_fresh(",
    ".is_held(",
    "renewed_at",
];

/// A plan decided in full under the cleanup fence — every ownership,
/// holder and inventory question answered — before anything changes
/// (design.md, "Deletion and cleanup invariants"). Built only by [`decide`];
/// [`remove`], the one unlink path, takes one.
#[derive(Debug)]
pub struct Planned<P>(P);

impl<P> Planned<P> {
    pub fn get(&self) -> &P {
        &self.0
    }

    pub fn into_plan(self) -> P {
        self.0
    }

    /// A part of the decided plan, still decided.
    pub fn map<Q>(self, f: impl FnOnce(P) -> Q) -> Planned<Q> {
        Planned(f(self.0))
    }
}

impl<P> Planned<P> {
    /// Two parts of the decided plan, both still decided.
    pub fn unzip<A, B>(self, f: impl FnOnce(P) -> (A, B)) -> (Planned<A>, Planned<B>) {
        let (a, b) = f(self.0);
        (Planned(a), Planned(b))
    }
}

impl<P> Planned<Option<P>> {
    /// `None` when the plan decided there is nothing to do.
    pub fn transpose(self) -> Option<Planned<P>> {
        self.0.map(Planned)
    }
}

/// Decides a plan: the only way to get a [`Planned`] value, so a removal
/// can only run on a plan that succeeded. It plans only under the cleanup
/// fence ([`fenced`]): the removal that follows in the same fenced step then
/// runs before any claim can change what the plan read (R19A-1).
pub fn decide<P>(plan: impl FnOnce() -> Result<P>) -> Result<Planned<P>> {
    if !fence_held() {
        return Err(Error::Internal(
            "a cleanup planned outside the cleanup fence (cleanup::fenced)".into(),
        ));
    }
    plan().map(Planned)
}

/// Calls that unlink or move away files.
const UNLINKS: &[&str] = &[
    "remove_file(",
    "remove_dir_all(",
    "remove_dir(",
    "remove_tree(",
    "remove_entry(",
    "fs::rename(",
    "unlink(",
];

/// The source check of the one removal operation: every production line of
/// `source` (file `file`, outside every `#[cfg(test)]` item,
/// [`production_lines`]) that unlinks or moves a file away outside the
/// functions named in `allowed` — what the test names as removing no
/// recording- or person-derived file (an intent, a temporary). A recording-
/// or person-derived file goes only through [`remove`]. An `allowed`
/// function that is not found is reported, so a rename cannot switch the
/// check off. Returns `file:line: what` for each finding.
#[doc(hidden)]
pub fn unlinks_outside_remove(file: &str, source: &str, allowed: &[&str]) -> Vec<String> {
    let lines: Vec<&str> = source.lines().collect();
    let production = production_lines(source);
    let mut found = Vec::new();
    let mut skip = vec![false; lines.len()];
    for name in allowed {
        let Some(start) = (0..lines.len()).position(|n| production[n] && lines[n].contains(name))
        else {
            found.push(format!("{file}: allowed region {name:?} not found"));
            continue;
        };
        let indent = &lines[start][..lines[start].len() - lines[start].trim_start().len()];
        let close = format!("{indent}}}");
        let stop = lines[start..]
            .iter()
            .position(|l| *l == close)
            .map_or(lines.len(), |n| start + n + 1);
        skip[start..stop].fill(true);
    }
    for (n, line) in lines.iter().enumerate() {
        let code = line.split("//").next().unwrap_or("");
        if !production[n] || skip[n] || line.trim_start().starts_with("///") {
            continue;
        }
        for call in UNLINKS {
            if contains_token(code, call) {
                found.push(format!(
                    "{file}:{}: {call} outside cleanup::remove in {line:?}",
                    n + 1
                ));
            }
        }
    }
    found
}

/// `source` with `line` inserted as the first line of the body of the
/// function whose signature contains `region`: a source check's test plants
/// a violation inside real production code with it.
#[doc(hidden)]
pub fn planted(source: &str, region: &str, line: &str) -> String {
    let mut lines: Vec<&str> = source.lines().collect();
    let Some(start) = lines.iter().position(|l| l.contains(region)) else {
        return source.to_owned();
    };
    let body = lines[start..]
        .iter()
        .position(|l| l.trim_end().ends_with('{'))
        .map_or(lines.len() - 1, |n| start + n);
    lines.insert(body + 1, line);
    lines.join("\n")
}

/// Whether `code` holds `token`, not as the start of a longer identifier
/// (`.lease` is not in `self.lease_now()`).
fn contains_token(code: &str, token: &str) -> bool {
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    code.match_indices(token)
        .any(|(at, _)| !token.ends_with(ident) || !code[at + token.len()..].starts_with(ident))
}

/// The source check behind the tests that keep cleanup code on these
/// helpers: the lines of `source` (file `file`) that ask the file system
/// with a question answering "no" when it could not look, that drop an
/// error, or that decide ownership ([`OWNERSHIP_OUTSIDE`]) or a holder's
/// status ([`HOLDER_OUTSIDE`]) themselves instead of asking this module.
/// Each of `regions` is checked from the first line containing it to the
/// closing brace at that line's indentation; `""` checks the whole file
/// but its `#[cfg(test)]` items ([`production_lines`]). `.is_file()`, `.is_dir()`, `.ok()` and
/// `let Ok(` are allowed on an entry's type or metadata already read, or on
/// a parse result, when the line or the one before says `// inspected:`. A
/// region that is not found is reported too, so a rename cannot switch the
/// check off. Returns `file:line: what in "line"` for each finding.
#[doc(hidden)]
pub fn unchecked_inspections(file: &str, source: &str, regions: &[&str]) -> Vec<String> {
    let lines: Vec<&str> = source.lines().collect();
    let production = production_lines(source);
    let mut found = Vec::new();
    for region in regions {
        let range = if region.is_empty() {
            0..lines.len()
        } else {
            let Some(start) =
                (0..lines.len()).position(|n| production[n] && lines[n].contains(region))
            else {
                found.push(format!("{file}: region {region:?} not found"));
                continue;
            };
            let indent = &lines[start][..lines[start].len() - lines[start].trim_start().len()];
            let close = format!("{indent}}}");
            let end = lines[start..]
                .iter()
                .position(|l| *l == close)
                .map_or(lines.len(), |n| start + n + 1);
            start..end
        };
        for n in range {
            if !production[n] {
                continue;
            }
            let line = lines[n];
            let code = line.split("//").next().unwrap_or("");
            for variant in [
                "Ownership::Mine",
                "Ownership::Another",
                "Ownership::Unknown",
            ] {
                if code.contains(variant) {
                    found.push(format!(
                        "{file}:{}: {variant} outside cleanup.rs (use Ownership::from_evidence / \
                         may_be_mine) in {line:?}",
                        n + 1
                    ));
                }
            }
            for banned in [
                ".exists()",
                ".try_exists(",
                "unwrap_or_default()",
                "filter_map(Result::ok)",
                ".flatten()",
                "fs::read_dir(",
                "let _ = ",
            ] {
                if code.contains(banned) {
                    found.push(format!("{file}:{}: {banned} in {line:?}", n + 1));
                }
            }
            for banned in OWNERSHIP_OUTSIDE {
                if code.contains(banned) {
                    found.push(format!(
                        "{file}:{}: {banned} decides ownership outside cleanup.rs (use \
                         Job::owner / cleanup::job_owner / cleanup::meeting_owner) in {line:?}",
                        n + 1
                    ));
                }
            }
            for banned in HOLDER_OUTSIDE {
                if contains_token(code, banned) {
                    found.push(format!(
                        "{file}:{}: {banned} decides a holder's status outside cleanup.rs (use \
                         Queue::holder: cleanup::Holder) in {line:?}",
                        n + 1
                    ));
                }
            }
            let inspected = line.contains("// inspected:")
                || n.checked_sub(1)
                    .is_some_and(|p| lines[p].contains("// inspected:"));
            for guarded in [".is_file()", ".is_dir()", ".ok()", "if let Ok(", "let Ok("] {
                if code.contains(guarded) && !inspected {
                    found.push(format!(
                        "{file}:{}: {guarded} without `// inspected:` in {line:?}",
                        n + 1
                    ));
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r23_openable_file_is_portable() {
        let source = include_str!("cleanup.rs");
        assert!(
            source
                .lines()
                .zip(production_lines(source))
                .all(|(line, production)| !production || !line.contains("target_os")),
            "cleanup must not choose OS-specific open flags"
        );
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("recording.wav");
        assert!(!openable_file(&file).unwrap());
        assert!(!openable_file(dir.path()).unwrap());
        fs::write(&file, b"synthetic recording").unwrap();
        assert!(openable_file(&file).unwrap());
    }

    /// Part 4: a cleanup path that compares identifiers or lease times
    /// itself fails the check, whatever else it does right.
    #[test]
    fn the_source_check_finds_ownership_and_holder_rules_outside_this_module() {
        let source = "fn a() {\n    if job_refers_to(&job, &m) {}\n    let s = m.source_id.as_deref() == \
                      Some(x);\n}\nfn b() {\n    if lease.is_fresh(at, stale_after) {}\n    \
                      queue.is_held(&job, probe);\n}\nfn c() {\n    \
                      job.owner(&target).may_be_mine();\n    queue.holder(&job, probe, \
                      self.lease_now()).may_write();\n}\n";
        let found = unchecked_inspections("f.rs", source, &["fn a(", "fn b(", "fn c("]);
        assert_eq!(found.len(), 5, "{found:#?}");
        assert!(found[0].starts_with("f.rs:2: job_refers_to( decides ownership"));
        assert!(found[1].starts_with("f.rs:3: source_id.as_deref() == decides ownership"));
        assert!(found[2].starts_with("f.rs:6: stale_after decides a holder's status"));
        assert!(found[3].starts_with("f.rs:6: .is_fresh( decides a holder's status"));
        assert!(found[4].starts_with("f.rs:7: .is_held( decides a holder's status"));
    }

    #[test]
    fn the_source_check_finds_unchecked_questions_and_missing_regions() {
        let source = "fn a() {\n    if p.exists() {}\n}\nfn b() {\n    // inspected: parsed\n    \
                      x.ok();\n    y.is_file();\n}\n#[cfg(test)]\nfn c() { z.exists(); }\n";
        assert_eq!(
            unchecked_inspections("f.rs", source, &["fn a(", "fn b(", "fn gone("]),
            [
                "f.rs:2: .exists() in \"    if p.exists() {}\"",
                "f.rs:7: .is_file() without `// inspected:` in \"    y.is_file();\"",
                "f.rs: region \"fn gone(\" not found",
            ]
        );
        assert_eq!(unchecked_inspections("f.rs", source, &[""]).len(), 2);
    }

    #[test]
    fn only_evidence_naming_something_else_makes_another_owner() {
        assert_eq!(Ownership::from_evidence(true, true), Ownership::Mine);
        assert_eq!(Ownership::from_evidence(true, false), Ownership::Mine);
        assert_eq!(Ownership::from_evidence(false, true), Ownership::Another);
        assert_eq!(Ownership::from_evidence(false, false), Ownership::Unknown);
        assert!(Ownership::Mine.may_be_mine() && Ownership::Unknown.may_be_mine());
        assert!(!Ownership::Another.may_be_mine());
        assert!(Ownership::Mine.names_target() && !Ownership::Unknown.names_target());
        assert_eq!(
            Ownership::Unknown.whose("recording s-1"),
            "whether it belongs to recording s-1 cannot be told"
        );
    }

    /// Part 4 (R15A-1, R15A-4): evidence of another owner counts only on an
    /// identifier the target has too, in the namespace it belongs to.
    #[test]
    fn job_evidence_decides_only_on_identifiers_both_sides_have() {
        use crate::queue::{IMPORT_KIND, MANIFEST_KIND, RECORD_FINAL_KIND};
        let mine = Ownership::from_evidence(true, true);
        let another = Ownership::from_evidence(false, true);
        let unknown = Ownership::from_evidence(false, false);
        let mut copied = crate::schema::tests::sample_meeting();
        copied.source_id = None;
        let sha = copied.recording.as_ref().unwrap().sha256.clone();
        let mut imported = copied.clone();
        imported.source_id = Some("recording:s-1".into());
        let mut recorded = copied.clone();
        recorded.source = Source::Recording;
        recorded.source_id = Some("recording:s-1".into());
        let owner = |kind: &str, key: &str, input: serde_json::Value, m: &Meeting| {
            job_owner(kind, key, &input, &CleanupTarget::Meeting(m))
        };
        // A manifest entry may take a meeting without a source ID over by its
        // audio: its source ID alone decides nothing; its hash does.
        let entry = serde_json::json!({ "source_id": "archive-47" });
        assert_eq!(
            owner(MANIFEST_KIND, "archive-47", entry.clone(), &copied),
            unknown
        );
        let hashed = serde_json::json!({ "source_id": "archive-47", "sha256": sha });
        assert_eq!(owner(MANIFEST_KIND, "archive-47", hashed, &copied), mine);
        let other = serde_json::json!({ "source_id": "archive-47", "sha256": "e".repeat(64) });
        assert_eq!(owner(MANIFEST_KIND, "archive-47", other, &copied), another);
        // Against a meeting that has a source ID, another one decides.
        assert_eq!(
            owner(MANIFEST_KIND, "archive-47", entry, &imported),
            another
        );
        // An ambiguous manifest key cannot authorize revocation.
        assert_eq!(
            owner(MANIFEST_KIND, &sha, serde_json::Value::Null, &copied),
            unknown
        );
        assert_eq!(
            owner(
                MANIFEST_KIND,
                "archive-47",
                serde_json::Value::Null,
                &copied
            ),
            unknown
        );
        // `recording:<s>` is a session only for a recording.
        let final_job = |m: &Meeting| owner(RECORD_FINAL_KIND, "s-1", serde_json::Value::Null, m);
        assert_eq!(final_job(&imported), another);
        assert_eq!(final_job(&recorded), mine);
        assert_eq!(CleanupTarget::Meeting(&imported).session(), None);
        let derived = CleanupTarget::Meeting(&imported).derived_job_ids();
        assert!(!derived.contains(&JobId::for_key(RECORD_FINAL_KIND, "s-1")));
        assert!(derived.contains(&JobId::for_key(MANIFEST_KIND, "recording:s-1")));
        let derived = CleanupTarget::Meeting(&recorded).derived_job_ids();
        assert!(!derived.contains(&JobId::for_key(MANIFEST_KIND, "recording:s-1")));
        // A manifest job named like a recording's session, for other audio,
        // is not the recording's.
        let named_like =
            serde_json::json!({ "source_id": "recording:s-1", "sha256": "e".repeat(64) });
        assert_eq!(
            owner(MANIFEST_KIND, "recording:s-1", named_like, &recorded),
            another
        );
        // For a session, only record jobs can be its own.
        let session = CleanupTarget::Session("s-1");
        let lost = serde_json::Value::Null;
        assert_eq!(
            job_owner(MANIFEST_KIND, "archive-47", &lost, &session),
            another
        );
        assert_eq!(job_owner(IMPORT_KIND, &sha, &lost, &session), another);
        assert_eq!(job_owner("newer-kind", "opaque", &lost, &session), unknown);
    }

    /// Part 4 (R15A-2, R15A-4): whose a meeting is for a discard, from what
    /// its file says, readable or torn.
    #[test]
    fn a_meeting_is_a_sessions_only_when_it_says_so_as_a_recording() {
        let mine = Ownership::from_evidence(true, true);
        let another = Ownership::from_evidence(false, true);
        let unknown = Ownership::from_evidence(false, false);
        for (recording, source_id, owner) in [
            (Some(true), Some("recording:s-1"), mine),
            (Some(true), Some("recording:s-2"), another),
            (Some(true), None, unknown),
            (Some(true), Some(""), unknown),
            (Some(true), Some("recording:"), unknown),
            (Some(true), Some("import:x"), unknown),
            (Some(false), Some("recording:s-1"), another),
            (Some(false), None, another),
            (None, Some("recording:s-1"), mine),
            (None, Some("recording:s-2"), another),
            (None, Some("import:x"), unknown),
            (None, Some(""), unknown),
            (None, None, unknown),
        ] {
            assert_eq!(
                meeting_owner(recording, source_id, "s-1"),
                owner,
                "{recording:?} {source_id:?}"
            );
        }
        let torn = br#"{"source":"recording","source_id":"","schema":"#;
        assert_eq!(damaged_meeting_owner(torn, "s-1"), unknown);
    }

    /// Part 4 (R15A-6): the one holder rule and its readings.
    #[test]
    fn the_holder_rule_reads_one_lease_three_ways() {
        use crate::process::ProcessProbe;
        struct Alive(bool);
        impl ProcessProbe for Alive {
            fn is_alive(&self, _pid: u32) -> bool {
                self.0
            }
            fn current_pid(&self) -> u32 {
                1
            }
        }
        let at = crate::schema::now();
        let stale_after = TimeDelta::seconds(15);
        let lease = |age: i64, token: &str| Lease {
            pid: 7,
            token: token.into(),
            renewed_at: at - TimeDelta::seconds(age),
        };
        let of = |age, token, alive| {
            Holder::of(Some(&lease(age, token)), at, stale_after, &Alive(alive))
        };
        assert_eq!(
            Holder::of(None, at, stale_after, &Alive(true)),
            Holder::Gone
        );
        assert_eq!(of(1, "t", true), Holder::Running);
        assert_eq!(of(60, "t", true), Holder::Stalled);
        assert_eq!(of(1, "t", false), Holder::Committing);
        assert_eq!(of(60, "t", false), Holder::Gone);
        assert_eq!(of(3_600, "t", true), Holder::Gone);
        // A revoked lease no longer commits: only a live process counts.
        assert_eq!(of(1, queue::REVOKED_TOKEN, false), Holder::Gone);
        assert_eq!(of(60, queue::REVOKED_TOKEN, true), Holder::Stalled);
        assert!(Holder::Running.running() && !Holder::Stalled.running());
        assert!(Holder::Committing.may_write() && !Holder::Gone.may_write());
        assert!(Holder::Stalled.live() && !Holder::Committing.live());
    }

    #[test]
    fn a_torn_record_says_only_what_it_completed() {
        let pairs = |b: &[u8]| top_level_strings(b);
        assert!(pairs(br#"{"schema":1,"id":"#).is_empty());
        assert!(pairs(b"").is_empty() && pairs(b"[1]").is_empty());
        assert_eq!(
            pairs(br#"{ "schema": 2, "nested": {"source_id": "x", "a": [1, "]"]}, "source_id": "import:y", torn"#),
            [("source_id".to_owned(), "import:y".to_owned())]
        );
        // A string cut short is no value; an escaped quote stays inside.
        assert!(pairs(br#"{"source_id": "recording:s-1"#).is_empty());
        assert_eq!(
            pairs(br#"{"t": "a \"b\"", "source": "recording""#),
            [
                ("t".to_owned(), "a \"b\"".to_owned()),
                ("source".to_owned(), "recording".to_owned()),
            ]
        );
    }

    /// Test-only items are skipped wherever they are; production code after
    /// one is still checked (R19A-4: the scan used to stop at the first).
    #[test]
    fn production_lines_skip_only_test_items() {
        let source = "fn a() {\n    one();\n}\n#[cfg(test)]\nthread_local! {\n    static X: u8 = 0;\n}\n\
                      #[cfg(test)]\nuse x::y;\nstruct S {\n    #[cfg(test)]\n    f: u8,\n    g: u8,\n}\n\
                      fn b() {\n    two();\n}\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\n";
        let mask = production_lines(source);
        let kept: Vec<&str> = source
            .lines()
            .zip(&mask)
            .filter(|(_, p)| **p)
            .map(|(l, _)| l)
            .collect();
        assert!(kept.contains(&"    two();") && kept.contains(&"    g: u8,"));
        assert!(!kept.contains(&"    static X: u8 = 0;"));
        assert!(!kept.contains(&"    f: u8,") && !kept.contains(&"    fn t() {}"));
    }

    /// A plan is made only under the cleanup fence (R19A-1): `decide`
    /// refuses outside it, and the fence is held by this thread inside.
    #[test]
    fn a_plan_runs_only_under_the_cleanup_fence() {
        let dir = tempfile::tempdir().unwrap();
        assert!(decide(|| Ok(())).is_err());
        assert!(!fence_held());
        fenced(dir.path(), || {
            assert!(fence_held());
            // Nested steps reuse the fence this thread holds.
            fenced(dir.path(), || decide(|| Ok(())).map(|_| ()))?;
            // Another thread waits for it.
            let other = dir.path().to_owned();
            let waited = std::thread::spawn(move || {
                crate::lock::CleanupFence::acquire(&other, std::time::Duration::from_millis(200))
                    .map(|_| ())
            })
            .join()
            .unwrap();
            assert_eq!(waited.unwrap_err().code(), "library_busy");
            Ok(())
        })
        .unwrap();
        assert!(!fence_held());
        crate::lock::CleanupFence::acquire(dir.path(), std::time::Duration::ZERO).unwrap();
    }

    /// The production source files of the engine crates (tests excluded).
    fn engine_sources() -> Vec<(String, String)> {
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut out = Vec::new();
        let mut stack: Vec<PathBuf> = [
            "broscribe-core",
            "broscribe-pipeline",
            "broscribe-capture",
            "broscribe-cli",
            "broscribe-integrations",
            "broscribed",
            "broscribe-worker",
            "broscribe-transcribe",
        ]
        .iter()
        .map(|c| crates.join(c).join("src"))
        .collect();
        while let Some(dir) = stack.pop() {
            for entry in entries(&dir).unwrap() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                // inspected: the entry's own type
                if entry.file_type().unwrap().is_dir() {
                    if name != "tests" {
                        stack.push(path);
                    }
                } else if name.ends_with(".rs")
                    && !matches!(name.as_str(), "tests.rs" | "testutil.rs" | "fakes.rs")
                {
                    let file = path
                        .strip_prefix(crates)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push((file, fs::read_to_string(&path).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    /// Every production line that writes or places recording audio is in a
    /// region [`RECORDING_LOCATIONS`] lists (so a removal plans from it), or
    /// is listed as no meeting recording; a new location written without
    /// being listed fails here, and so does a listed region that is gone.
    #[test]
    fn every_recording_write_is_in_a_listed_location() {
        let sources = engine_sources();
        let mut found = Vec::new();
        for (file, source) in &sources {
            found.extend(unlisted_recording_writers(file, source));
        }
        for (file, region) in RECORDING_LOCATIONS
            .iter()
            .flat_map(|l| l.regions.iter())
            .chain(NOT_A_MEETING_RECORDING)
        {
            if !sources.iter().any(|(f, s)| f == file && s.contains(region)) {
                found.push(format!("{file}: listed region {region:?} not found"));
            }
        }
        assert!(found.is_empty(), "{found:#?}");
        // A planted writer in real production code that lists none.
        let (file, source) = sources
            .iter()
            .find(|(f, _)| f == "broscribe-pipeline/src/retention.rs")
            .unwrap();
        let violation = planted(source, "fn commit_meeting(", "    fs::copy(&a, &b)?;");
        assert_eq!(unlisted_recording_writers(file, &violation).len(), 1);
        // And one in the capture journal outside its listed writers (R20A-11).
        let (file, source) = sources
            .iter()
            .find(|(f, _)| f == "broscribe-capture/src/journal.rs")
            .unwrap();
        let violation = planted(
            source,
            "pub fn segment(",
            "        let _ = chunk_path(dir, t, 0);",
        );
        assert_eq!(unlisted_recording_writers(file, &violation).len(), 1);
    }

    /// Every production writer of replaceable library, journal or queue
    /// sidecars/metadata goes through an audited checked writer. A new
    /// unchecked writer of `roster.json`, `captions.jsonl`, `calendar.json`,
    /// `title.json`, `.broscribe-saved.json`, `hints.json`, `meeting-id` or
    /// proof files fails this test.
    #[test]
    fn every_replaceable_metadata_writer_is_checked_and_listed() {
        const WRITER_CALLS: &[&str] = &[
            "write_journal_metadata(",
            "write_journal_metadata_checked(",
            "record_journal_metadata_mark",
            "write_atomic_checked(",
            "write_atomic_checked_with_mode(",
            "publish_new_file(",
            "save_meeting_keeping_templates(",
            "save_meeting_for_template(",
            "PreparedFile {",
            "cleanup::PreparedFile",
            "prepare_verified_file(",
            "publish_verified_file(",
            "save_private(",
        ];
        const RAW_WRITES: &[&str] = &[
            "write_atomic(",
            "write_atomic_with_mode(",
            "write_json_atomic(",
            "fs::write(",
        ];
        const SIDECARS: &[&str] = &[
            "\"roster.json\"",
            "\"captions.jsonl\"",
            "\"calendar.json\"",
            "\"title.json\"",
            "\".broscribe-saved.json\"",
            "\"hints.json\"",
            "\"meeting-id\"",
        ];
        const ALLOWED: &[(&str, &str)] = &[
            // Recents writes profile-local files under its own lock.
            ("broscribe-core/src/dictation.rs", "fn write_private("),
            (
                "broscribe-core/src/cleanup.rs",
                "pub fn write_journal_metadata_checked(",
            ),
            (
                "broscribe-core/src/cleanup.rs",
                "pub fn write_journal_metadata(",
            ),
            (
                "broscribe-core/src/cleanup.rs",
                "pub fn record_journal_metadata_mark_checked(",
            ),
            (
                "broscribe-core/src/fsutil.rs",
                "pub fn write_atomic_checked(",
            ),
            (
                "broscribe-core/src/fsutil.rs",
                "pub fn write_atomic_checked_with_mode(",
            ),
            ("broscribe-core/src/fsutil.rs", "fn replace("),
            ("broscribe-core/src/fsutil.rs", "pub fn publish_new_file("),
            (
                "broscribe-core/src/cleanup/removal.rs",
                "pub struct PreparedFile {",
            ),
            (
                "broscribe-core/src/cleanup/removal.rs",
                "impl PreparedFile {",
            ),
            (
                "broscribe-core/src/cleanup/removal.rs",
                "impl Drop for PreparedFile {",
            ),
            (
                "broscribe-core/src/cleanup/removal.rs",
                "fn prepare_verified_file(",
            ),
            (
                "broscribe-core/src/cleanup/removal.rs",
                "fn publish_verified_file(",
            ),
            (
                "broscribe-core/src/cleanup/removal.rs",
                "fn create_marked_file_with(",
            ),
            (
                "broscribe-core/src/cleanup/removal.rs",
                "pub fn prepare_verified_file(",
            ),
            (
                "broscribe-core/src/cleanup/removal.rs",
                "pub fn publish_verified_file(",
            ),
            ("broscribe-core/src/library.rs", "pub fn save_meeting("),
            (
                "broscribe-core/src/library.rs",
                "pub fn save_meeting_keeping_templates(",
            ),
            (
                "broscribe-core/src/library.rs",
                "pub fn save_meeting_for_template(",
            ),
            ("broscribe-core/src/library.rs", "fn write_meeting_at("),
            (
                "broscribe-core/src/lifecycle.rs",
                "fn replace_session_title(",
            ),
            (
                "broscribe-core/src/lifecycle.rs",
                "pub fn finish_saved_journal(",
            ),
            ("broscribe-core/src/queue.rs", "fn store_metadata("),
            ("broscribe-core/src/ops.rs", "fn forget_records("),
            (
                "broscribe-core/src/ops/person_edit.rs",
                "pub(super) fn rerender_keeping_templates(",
            ),
            (
                "broscribe-core/src/ops/person_merge.rs",
                "pub fn merge_people(",
            ),
            (
                "broscribe-integrations/src/calendar.rs",
                "pub fn save_private(",
            ),
            ("broscribe-pipeline/src/record.rs", "fn publish_pass("),
            (
                "broscribe-pipeline/src/import.rs",
                "pub(crate) struct PreparedAudio {",
            ),
            ("broscribe-pipeline/src/import.rs", "fn prepare_audio("),
            ("broscribe-pipeline/src/import.rs", "fn stage_move("),
            (
                "broscribe-pipeline/src/import.rs",
                "fn publish_conflict_receipt(",
            ),
            (
                "broscribe-pipeline/src/retention.rs",
                "fn save_retention_record(",
            ),
            (
                "broscribe-pipeline/src/template.rs",
                "fn template_published(",
            ),
            (
                "broscribe-pipeline/src/worker.rs",
                "fn playback_job_with_publication(",
            ),
            ("broscribe-platform/src/ffmpeg_encoder.rs", "fn encode("),
            (
                "broscribed/src/integrations.rs",
                "fn write_session_calendar(",
            ),
            ("broscribed/src/readers.rs", "pub(crate) fn append("),
        ];
        let check = |file: &str, source: &str| -> Vec<String> {
            let lines: Vec<&str> = source.lines().collect();
            let prod = production_lines(source);
            let mut skip = vec![false; lines.len()];
            for (f, region) in ALLOWED.iter().filter(|(f, _)| *f == file) {
                let _ = f;
                if let Some(start) =
                    (0..lines.len()).position(|n| prod[n] && lines[n].contains(region))
                {
                    let indent =
                        &lines[start][..lines[start].len() - lines[start].trim_start().len()];
                    let close = format!("{indent}}}");
                    let stop = lines[start..]
                        .iter()
                        .position(|l| *l == close)
                        .map_or(lines.len(), |n| start + n + 1);
                    skip[start..stop].fill(true);
                }
            }
            let mut bad = Vec::new();
            for (n, line) in lines.iter().enumerate() {
                if !prod[n] || skip[n] || line.trim_start().starts_with("///") {
                    continue;
                }
                let code = line.split("//").next().unwrap_or("");
                for token in WRITER_CALLS {
                    if contains_token(code, token) {
                        bad.push(format!("{file}:{}: unlisted {token} in {line:?}", n + 1));
                    }
                }
                if RAW_WRITES.iter().any(|t| contains_token(code, t))
                    && SIDECARS.iter().any(|s| code.contains(s))
                {
                    bad.push(format!("{file}:{}: raw sidecar write in {line:?}", n + 1));
                }
            }
            bad
        };
        let mut sources = engine_sources();
        sources.push((
            "broscribe-platform/src/ffmpeg_encoder.rs".into(),
            include_str!("../../broscribe-platform/src/ffmpeg_encoder.rs").into(),
        ));
        let mut found = Vec::new();
        for (file, source) in &sources {
            found.extend(check(file, source));
        }
        for (file, region) in ALLOWED {
            if !sources.iter().any(|(f, s)| f == file && s.contains(region)) {
                found.push(format!("{file}: listed region {region:?} not found"));
            }
        }
        assert!(found.is_empty(), "{found:#?}");
        let (file, source) = sources
            .iter()
            .find(|(f, _)| f == "broscribed/src/integrations.rs")
            .unwrap();
        let violation = planted(
            source,
            "pub(crate) fn snapshot_calendar(",
            "    let _ = cache.save_private(path);",
        );
        assert_eq!(check(file, &violation).len(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn inspection_tells_absent_from_unreadable() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("closed");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("audio.wav"), b"x").unwrap();
        assert!(entries(&tmp.path().join("missing")).unwrap().is_empty());
        assert!(!present(&tmp.path().join("missing")).unwrap());
        assert!(
            read_if_present(&tmp.path().join("missing"))
                .unwrap()
                .is_none()
        );
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
        let listed = entries(&dir);
        let looked = present(&dir.join("audio.wav"));
        let read = read_if_present(&dir.join("audio.wav"));
        let guarded = present_or_unknown(&dir.join("audio.wav"));
        let file = is_file(&dir.join("audio.wav"));
        let folder = is_dir(&dir.join("audio.wav"));
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(listed.is_err(), "an unreadable folder is not an empty one");
        assert!(looked.is_err(), "an unreachable file is not an absent one");
        assert!(read.is_err());
        assert!(guarded, "a guard that cannot look keeps guarding");
        assert!(file.is_err() && folder.is_err());
        assert!(is_file(&dir.join("audio.wav")).unwrap());
        assert!(!is_file(&tmp.path().join("missing")).unwrap());
        assert!(is_dir(&dir).unwrap() && !is_file(&dir).unwrap());
    }

    #[test]
    fn damaged_meeting_owner_fields_rejects_malformed_skipped_strings() {
        // Unpaired UTF-16 surrogate inside a skipped array must stop scanning
        // before a later `"source":"import"` field so ownership stays conservative.
        assert_eq!(
            damaged_meeting_owner_fields(br#"{"x":["\uD800"],"source":"import"}"#),
            DamagedMeetingOwner::Unknown
        );
        // Invalid raw UTF-8 inside a skipped string must likewise stop scanning.
        assert_eq!(
            damaged_meeting_owner_fields(b"{\"x\":[\"\xFF\"],\"source\":\"import\"}"),
            DamagedMeetingOwner::Unknown
        );
        // Valid escaped strings (including paired surrogates) still skip cleanly.
        assert_eq!(
            damaged_meeting_owner_fields(br#"{"x":["ok \u0041 \uD83D\uDE00"],"source":"import"}"#),
            DamagedMeetingOwner::Other
        );
    }
}
