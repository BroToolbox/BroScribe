//! Meeting and recording-session lifecycle shared by the daemon, CLI, MCP and
//! app (design §7.1): user titles that reach a recording's live or stopped
//! session, permanent deletion of one meeting, and the cleanup of a
//! discarded recording.
//!
//! Durable fences, identifiers only (never titles, names or embeddings):
//! - **Session title sidecar** `<journal_root>/<session>/title.json`: the
//!   user's latest title for a recording not yet published as final. It is
//!   written and read only under the library lock, so the final publication
//!   (which reads it again inside its locked commit) sees every edit made
//!   before it and a later edit finds the published meeting instead.
//! - **Discard intent** `<journal_root>/.discard/<session>.json` and its
//!   publication fence `<session>.fence`, outside the removable journal.
//!   The fence is written before the intent and released last after cleanup,
//!   or by a matching receipt in the library's `.discard-dismissed` directory.
//! - **Pending removal** `<library>/.cleanup-pending.json`
//!   ([`cleanup::PENDING_FILE`]): a deletion or discard is one removal
//!   ([`cleanup::remove`]) under the library lock and the cleanup fence.
//!   With anything not proven nothing changes and the target is listed
//!   there with its items and the one instruction; Try again runs it again.
//!   While a meeting's deletion is pending its ID is not handed out again
//!   ([`meeting_deleted`]). Markers (`.deleting/<meeting>.json`) of earlier
//!   versions become ordinary pending entries ([`register_legacy_removals`]).
//!
//! Lock order is library → fence → queue, as everywhere. [`diagnose`]
//! reports what is pending, identifiers only, and changes nothing.
//!
//! Inspection follows design.md's "Deletion and cleanup invariants": every
//! question about the file system goes through [`crate::cleanup`]'s
//! helpers, and anything that could not be looked at or proven is a doubt
//! of the removal, never "absent" (`lifecycle/tests.rs` checks this file).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

use crate::cleanup::{self, DamagedMeetingOwner, Doubt, PendingEntry, Removal, Removed, Target};
use crate::config::MeetingDeleteActions;
use crate::index::Index;
use crate::ledger::{self, Ledger, Mark, Owner, Scope, Stores, Taken};
use crate::library::{CachedCandidate, MeetingCandidateCache, TolerantMeetingLookup, is_digits};
use crate::process::ProcessProbe;
use crate::queue::{JobId, Queue};
use crate::retention::PLAYBACK_CACHE_DIR;
use crate::schema::{self, Handling, Meeting, ProcessingStatus, VoiceprintKind, Voiceprints};
use crate::{Error, Library, MeetingId, PersonId, Result, WriteTx, fsutil, learning, ops};

/// Folder of capture journals inside the data folder.
pub const JOURNAL_DIR: &str = "journal";
/// A session journal's manifest (the capture crate writes it).
pub const SESSION_MANIFEST: &str = "session.json";
/// Append-only chunk write-ahead log paired with [`SESSION_MANIFEST`] while recording.
pub const SESSION_WAL: &str = "session.wal";
/// Journal format version written and read by the capture crate.
pub const SESSION_MANIFEST_VERSION: u32 = 1;

/// Computes the chained SHA-256 hex digest authenticating one `session.wal` line.
///
/// The header line chains from the fixed `"header"` domain separator; each
/// subsequent operation line chains from the previous line's 64-char hex digest.
pub fn wal_chain_hash(prev_chain: Option<&str>, json_payload: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut h = Sha256::new();
    match prev_chain {
        Some(prev) => h.update(prev.as_bytes()),
        None => h.update(b"header"),
    }
    h.update(b"\n");
    h.update(json_payload);
    crate::schema::hex(&h.finalize())
}

/// Splits a newline-free `session.wal` line formatted as `<64-hex> <json>`.
fn split_wal_line(line: &[u8]) -> Option<(&str, &[u8])> {
    if line.len() <= 65 || line[64] != b' ' {
        return None;
    }
    if !line[..64]
        .iter()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    // inspected: UTF-8 decode on an already ASCII-hex-validated byte slice, not I/O
    let Ok(hex) = std::str::from_utf8(&line[..64]) else {
        return None;
    };
    Some((hex, &line[65..]))
}

/// Verified prefix of a `session.wal` file.
pub struct VerifiedWalPrefix<'a> {
    pub header_json: &'a [u8],
    pub entries: Vec<&'a [u8]>,
    pub truncated: bool,
}

/// Verifies the header line and longest hash-chained valid entry prefix of
/// `wal_bytes`. Stops cleanly at the first torn, zeroed, or hash-mismatched
/// line instead of failing the entire WAL. Returns `None` if no valid
/// authenticated header line is present.
pub fn verify_wal_prefix(wal_bytes: &[u8]) -> Option<VerifiedWalPrefix<'_>> {
    let last_nl = wal_bytes.iter().rposition(|&b| b == b'\n')?;
    let mut truncated = last_nl + 1 < wal_bytes.len();
    let mut lines = wal_bytes[..last_nl].split(|&b| b == b'\n');
    let first = lines.next()?;
    let (header_hex, header_json) = split_wal_line(first)?;
    if wal_chain_hash(None, header_json) != header_hex {
        return None;
    }
    let mut prev = header_hex;
    let mut entries = Vec::new();
    for line in lines {
        let Some((hex, payload)) = split_wal_line(line) else {
            truncated = true;
            break;
        };
        if wal_chain_hash(Some(prev), payload) != hex {
            truncated = true;
            break;
        }
        entries.push(payload);
        prev = hex;
    }
    Some(VerifiedWalPrefix {
        header_json,
        entries,
        truncated,
    })
}

/// Require a supported format before using any partial manifest for ownership.
#[derive(Clone, Deserialize)]
#[serde(try_from = "u32")]
pub(crate) struct JournalVersion;

impl TryFrom<u32> for JournalVersion {
    type Error = String;

    fn try_from(version: u32) -> std::result::Result<Self, Self::Error> {
        if version != SESSION_MANIFEST_VERSION {
            return Err(format!("unsupported journal version {version}"));
        }
        Ok(Self)
    }
}
/// The session's user title sidecar, inside its journal folder.
pub const SESSION_TITLE: &str = "title.json";
/// Discard intents, inside the journal root but outside every session folder.
pub const DISCARD_DIR: &str = ".discard";
/// Deletion markers, inside the library but outside every meeting folder.
pub const DELETING_DIR: &str = ".deleting";
/// Staging folder deleted meeting folders are renamed into before removal.
pub const DELETED_DIR: &str = ".deleted";

/// The recording session is not the active or a stopped, unsaved one.
pub const STALE_SESSION: &str = "stale_session";
/// The recording was discarded: nothing of it may be published.
pub const RECORDING_DISCARDED: &str = "recording_discarded";

/// The profile's journal root, isolated from inherited files after a copy.
pub fn journal_root(data_dir: &Path) -> PathBuf {
    crate::maintenance::profile_storage(data_dir, &data_dir.join(JOURNAL_DIR))
}

fn require_local_recording(
    lib: &Library,
    owner: &Owner,
    discard_journals: Option<&Path>,
    removal: Option<&mut Removal>,
) -> Result<()> {
    lib.require_confirmed_profile_location()?;
    let local = discard_journals.or_else(|| lib.cleanup_profile().filter(|_| lib.copied_profile()));
    if let Some(local) = local {
        let store = ledger::Store::library(lib.root());
        let ledger = match (store.read(owner), removal) {
            (Err(_), Some(removal)) => {
                removal.doubt(store.file(owner), Doubt::RestoreLedger);
                return Ok(());
            }
            (result, _) => result?,
        };
        for entry in ledger.into_iter().flat_map(|ledger| ledger.entries) {
            let Mark::Job {
                id,
                journal: Some(path),
            } = entry.mark
            else {
                continue;
            };
            if cleanup::journal_in_profile(&path, local)
                || moved_recording_job_is_local(lib, &id, &path, local)?
            {
                continue;
            }
            return Err(Error::Service {
                code: "cleanup_other_profile",
                message: cleanup::OTHER_PROFILE.into(),
            });
        }
    }
    Ok(())
}

/// A moved profile can still own the original job named by its ledger mark.
fn moved_recording_job_is_local(
    lib: &Library,
    id: &str,
    original: &Path,
    local: &Path,
) -> Result<bool> {
    let Some(session) = original
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| is_session_id(name))
    else {
        return Ok(false);
    };
    let Some(queue) = Queue::open_existing(lib.root())? else {
        return Ok(false);
    };
    match queue.get(&JobId::parse(id)?) {
        Ok(job) => Ok(job.recording_journal(session) == Some(original)
            && lib.matches_recording_job_journal(&job, session, &local.join(session))),
        Err(Error::NotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// `<journal_root>/<session_id>`; session IDs are `[A-Za-z0-9_-]+`.
pub fn session_dir(journal_root: &Path, session_id: &str) -> Result<PathBuf> {
    check_session_id(session_id)?;
    Ok(journal_root.join(session_id))
}

fn check_session_id(session_id: &str) -> Result<()> {
    if !is_session_id(session_id) {
        return Err(Error::InvalidInput(format!(
            "invalid recording session id {session_id:?}"
        )));
    }
    Ok(())
}

/// Whether `s` is a valid recording session ID (`[A-Za-z0-9_-]+`).
pub fn is_session_id(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The recording session a meeting was published from, if it is a
/// recording with a valid session ID ([`cleanup::recording_session`]).
pub use crate::cleanup::recording_session;

/// The `stale_session` error.
pub fn stale_session(session_id: &str) -> Error {
    Error::Service {
        code: STALE_SESSION,
        message: format!("recording session {session_id} is not running or waiting to be saved"),
    }
}

/// The `recording_discarded` error.
pub fn discarded(session_id: &str) -> Error {
    Error::Service {
        code: RECORDING_DISCARDED,
        message: format!("recording session {session_id} was discarded"),
    }
}

// ---- session title sidecar ----

/// The user's latest title for a recording session (`title.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTitle {
    pub title: String,
    pub set_at: DateTime<FixedOffset>,
}

/// The session's user title when its sidecar belongs to this capture.
pub fn read_session_title(session_dir: &Path) -> Result<Option<SessionTitle>> {
    owned_journal_file(session_dir, SESSION_TITLE)?
        .map(|(_, bytes)| serde_json::from_slice(&bytes).map_err(|e| Error::Schema(e.to_string())))
        .transpose()
}

/// The title to use for display or publication, and any title file kept unused.
pub fn recording_title(
    library: &Library,
    dir: &Path,
    session: &str,
) -> (Option<SessionTitle>, Option<cleanup::LeftItem>) {
    let path = dir.join(SESSION_TITLE);
    match read_session_title(dir) {
        Ok(Some(title)) => return (Some(title), None),
        Ok(None) if matches!(cleanup::present(&path), Ok(false)) => return (None, None),
        Ok(None) | Err(_) => {}
    }
    let proof = cleanup::present(&cleanup::journal_proof_path(&path)).unwrap_or(true);
    if !proof
        && cleanup::regular_file(&path).unwrap_or(false)
        && dir
            .parent()
            .is_some_and(|root| journal_is_frozen_legacy(library, root, session).unwrap_or(false))
        // inspected: an unreadable title is kept even in a legacy journal.
        && let Ok(title) = fsutil::read_json(&path)
    {
        return (Some(title), None);
    }
    let reason = if proof {
        cleanup::Left::Changed
    } else {
        cleanup::Left::Unlisted
    };
    (None, Some(cleanup::LeftItem { path, reason }))
}

/// The user title or the title recorded in the manifest.
pub fn display_recording_title(
    library: &Library,
    session_dir: &Path,
    session: &str,
) -> Option<String> {
    if let Some(title) = recording_title(library, session_dir, session).0 {
        return Some(title.title);
    }
    match fsutil::read_json::<serde_json::Value>(&session_dir.join(SESSION_MANIFEST)) {
        Ok(manifest) => manifest["meta"]["title"].as_str().map(str::to_owned),
        Err(Error::NotFound(_)) => None,
        Err(error) => {
            tracing::debug!(code = error.code(), "reading the original recording title");
            None
        }
    }
}

/// Writes `title` unless the sidecar holds a later edit; mode 0600.
fn write_session_title(session_dir: &Path, title: &SessionTitle) -> Result<()> {
    if read_session_title(session_dir)?.is_some_and(|t| t.set_at > title.set_at) {
        return Ok(());
    }
    replace_session_title(session_dir, title)
}

fn replace_session_title(session_dir: &Path, title: &SessionTitle) -> Result<()> {
    let path = session_dir.join(SESSION_TITLE);
    let mark = owned_journal_file(session_dir, SESSION_TITLE)?.map(|(mark, _)| mark);
    cleanup::write_journal_metadata_checked(&path, title, mark.as_ref()).map(|_| ())
}

// ---- discard intents ----

/// A durable request to discard a recording session; identifiers only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct DiscardIntent {
    session_id: String,
    created_at: DateTime<FixedOffset>,
    #[serde(default)]
    request_id: String,
    /// Explicit deletion of a legacy journal that cannot be attributed to a library.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    journal_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    capture: Option<Mark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    live_sidecar: Option<(cleanup::FileIdentity, Mark)>,
    /// Confirmed journal state (absences, file identities, and full marks)
    /// bound at preview/confirm time for missing-chunk or post-partial discard.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    journal_proof: Option<cleanup::DiscardJournalProof>,
}

/// `<journal_root>/.discard/<session>.json`.
pub fn discard_intent_path(journal_root: &Path, session_id: &str) -> Result<PathBuf> {
    check_session_id(session_id)?;
    Ok(journal_root
        .join(DISCARD_DIR)
        .join(format!("{session_id}.json")))
}

/// Records the intent durably (fsynced) before anything else of a discard.
pub fn write_discard_intent(journal_root: &Path, session_id: &str) -> Result<()> {
    write_discard(journal_root, session_id, false, None, None)
}

/// Binds the active Discard to the decision file present at admission.
pub fn write_active_discard_intent(
    lib: &Library,
    journal_root: &Path,
    session_id: &str,
) -> Result<()> {
    if discard_requested(lib.root(), journal_root, session_id)? {
        return Ok(());
    }
    write_discard(journal_root, session_id, false, Some(lib.root()), None)
}

/// Commit a discard of the journal itself, without touching any library.
pub fn write_legacy_discard_intent(journal_root: &Path, session_id: &str) -> Result<()> {
    write_discard(journal_root, session_id, true, None, None)
}

/// An explicit new discard can replace a marker whose old dismissal
/// couldn't identify its bytes. Write the new intent before retiring that receipt.
pub fn replace_discard_intent(
    tx: &crate::library::WriteTx<'_>,
    journal_root: &Path,
    session_id: &str,
    journal_only: bool,
) -> Result<()> {
    replace_discard_intent_with_proof(tx, journal_root, session_id, journal_only, None)
}

/// Like [`replace_discard_intent`], also persisting the confirmed journal
/// state snapshot (`journal_proof`) so cleanup planning and retries refuse if
/// missing audio returns or any file changes before unlink.
pub fn replace_discard_intent_with_proof(
    tx: &crate::library::WriteTx<'_>,
    journal_root: &Path,
    session_id: &str,
    journal_only: bool,
    journal_proof: Option<cleanup::DiscardJournalProof>,
) -> Result<()> {
    write_discard(
        journal_root,
        session_id,
        journal_only,
        (!journal_only).then(|| tx.root()),
        journal_proof,
    )?;
    cleanup::retire_unidentified_discard(tx, journal_root, session_id)
}

fn write_discard(
    journal_root: &Path,
    session_id: &str,
    journal_only: bool,
    library: Option<&Path>,
    journal_proof: Option<cleanup::DiscardJournalProof>,
) -> Result<()> {
    let path = discard_intent_path(journal_root, session_id)?;
    let journal = session_dir(journal_root, session_id)?;
    let capture = match discard_capture_mark(&journal) {
        Ok(mark) if capture_identity(&mark).is_some_and(|(id, _, _)| id == session_id) => {
            Some(mark)
        }
        // This intent will fence publication but cannot authorize unlinking a capture.
        _ => None,
    };
    let live_sidecar =
        match library.map(|root| crate::live_identity::check_sidecar(root, session_id)) {
            Some(Ok(crate::live_identity::SidecarCheck::Owned { stamp, .. })) => Some(stamp),
            _ => None, // Cleanup will recheck and report any file this intent cannot cover.
        };
    let intent = DiscardIntent {
        session_id: session_id.to_owned(),
        created_at: schema::now(),
        request_id: format!("{:032x}", rand::random::<u128>()),
        journal_only,
        capture,
        live_sidecar,
        journal_proof,
    };
    let bytes = serde_json::to_vec(&intent)
        .map_err(|e| Error::Internal(format!("serializing discard intent: {e}")))?;
    write_discard_fence(journal_root, session_id, &digest_discard(&bytes))?;
    fsutil::write_atomic_with_mode(&path, &bytes, Some(0o600))
}

/// Whether local discard evidence may exist, without consulting the library's
/// dismissal receipts. Evidence that cannot be looked at counts as present.
pub fn has_discard_intent(journal_root: &Path, session_id: &str) -> bool {
    is_session_id(session_id) && discard_intent_present(journal_root, session_id).unwrap_or(true)
}

fn discard_intent_present(journal_root: &Path, session_id: &str) -> Result<bool> {
    Ok(
        cleanup::present(&discard_fence_path(journal_root, session_id)?)?
            || cleanup::present(&discard_intent_path(journal_root, session_id)?)?,
    )
}

/// Whether the confirmed discard must leave library files and jobs alone.
pub fn is_legacy_discard(journal_root: &Path, session_id: &str) -> Result<bool> {
    Ok(read_discard(
        &discard_intent_path(journal_root, session_id)?,
        session_id,
        None,
    )?
    .is_some_and(|intent| intent.journal_only))
}

fn read_discard(
    path: &Path,
    session_id: &str,
    fence: Option<DiscardDigest>,
) -> Result<Option<DiscardIntent>> {
    let Some(bytes) = cleanup::read_if_present(path)? else {
        return Ok(None);
    };
    let intent: DiscardIntent = serde_json::from_slice(&bytes)
        .map_err(|e| Error::Schema(format!("{}: {e}", path.display())))?;
    if intent.session_id != session_id
        || intent.capture.as_ref().is_some_and(
            |mark| !matches!(mark, Mark::Capture { session, .. } if session == session_id),
        )
        || fence.is_some_and(|digest| {
            digest != digest_discard(&bytes)
                && (intent.capture.is_some()
                    || digest != digest_discard(intent.request_id.as_bytes()))
        })
    {
        return Err(Error::Schema(
            "discard intent belongs to a different request".into(),
        ));
    }
    Ok(Some(intent))
}

pub(crate) fn discard_capture_mark(dir: &Path) -> Result<Mark> {
    let meta = fs::symlink_metadata(dir).map_err(|error| Error::io_at(dir, error))?;
    // inspected: the journal's own type, without following a link.
    if !meta.is_dir() || !cleanup::regular_file(&dir.join(SESSION_MANIFEST))? {
        return Err(Error::Schema(
            "A discard needs a readable capture manifest.".into(),
        ));
    }
    ledger::capture_mark(dir)
}

fn capture_identity(mark: &Mark) -> Option<(&str, DateTime<FixedOffset>, Option<PathBuf>)> {
    let Mark::Capture {
        session,
        started_at,
        library,
    } = mark
    else {
        return None;
    };
    // inspected: the manifest's timestamp syntax, with no I/O.
    let started_at = DateTime::parse_from_rfc3339(started_at).ok()?;
    Some((
        session,
        started_at,
        library.as_deref().map(cleanup::path_identity),
    ))
}

fn bound_discard(root: &Path, session: &str) -> Result<Option<DiscardIntent>> {
    read_discard(
        &discard_intent_path(root, session)?,
        session,
        read_discard_fence(root, session)?,
    )
}

pub fn unbound_legacy_discard(root: &Path, session: &str) -> Result<bool> {
    Ok(bound_discard(root, session)?.is_some_and(|intent| intent.needs_confirmation()))
}

/// Whether `session_id`'s capture journal is frozen legacy audio (created by an
/// older version of BroScribe, i.e., unlisted in this profile's journal ledger
/// or marked legacy by migration). Returns `false` when the journal ledger
/// itself is damaged or awaiting repair so callers surface `RestoreLedger`.
pub fn journal_is_frozen_legacy(
    library: &Library,
    journal_root: &Path,
    session_id: &str,
) -> Result<bool> {
    let journal = session_dir(journal_root, session_id)?;
    let store = ledger::Store::journal(journal_root, library.root());
    let session = Owner::Session(session_id.to_owned());
    let check_owner = |owner: &Owner| -> Option<bool> {
        let file = store.file(owner);
        if store.awaiting_repair(&file) {
            return Some(false);
        }
        match store.read(owner) {
            Ok(Some(ledger)) => {
                let entry = ledger.entries.iter().find(|entry| {
                    entry.kind == ledger::Kind::Journal && store.resolve(entry) == journal
                });
                entry.map(|entry| ledger::is_legacy_entry(&ledger, entry))
            }
            Ok(None) => None,
            Err(_) => Some(false),
        }
    };
    if let Some(legacy) = check_owner(&session) {
        return Ok(legacy);
    }
    let lib_store = ledger::Store::library(library.root());
    match lib_store.read(&session) {
        Ok(Some(session_ledger)) => {
            if let Some(meeting_id) = session_ledger.meeting
                && let Some(legacy) = check_owner(&Owner::Meeting(meeting_id))
            {
                return Ok(legacy);
            }
        }
        Ok(None) => {}
        Err(_) => return Ok(false),
    }
    Ok(true)
}

pub const SAVED_JOURNAL: &str = ".broscribe-saved.json";

/// Whether capture journal `dir` still holds its manifest: a journal path
/// that is not a plain folder (a link, a file) counts as present, so only a
/// folder proven to have lost its manifest reads as gone.
pub fn journal_manifest_present(dir: &Path) -> Result<bool> {
    match fs::symlink_metadata(dir) {
        // inspected: metadata already read, a link is not followed
        Ok(meta) if meta.is_dir() => cleanup::present(&dir.join(SESSION_MANIFEST)),
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io_at(dir, e)),
    }
}

/// A removal may verify staged visual text without exposing its contents to
/// readers. Only a full-file proof for this name and capture is admissible.
pub fn journal_removal_mark(dir: &Path, name: &str) -> Result<Option<Mark>> {
    if name != cleanup::VISUAL_CONTEXT {
        return Ok(owned_journal_file(dir, name)?.map(|(mark, _)| mark));
    }
    let path = dir.join(name);
    if !cleanup::regular_file(&path)? {
        return Ok(None);
    }
    Ok(cleanup::verified_journal_metadata_mark(&path).filter(Mark::is_full_file))
}

/// The recorded mark and bytes of capture journal `dir`'s metadata file
/// `name` (title, roster, captions, calendar or saved marker), only when it
/// provably belongs to this capture: its bytes match their recorded
/// full-content proof, and a saved marker also names this journal's capture.
/// Staged visual text is never available to recording jobs through this API.
pub fn owned_journal_file(dir: &Path, name: &str) -> Result<Option<(Mark, Vec<u8>)>> {
    let path = dir.join(name);
    if name == SESSION_MANIFEST
        || name == cleanup::VISUAL_CONTEXT
        || !cleanup::CAPTURE_METADATA.contains(&name)
        || !cleanup::regular_file(&path)?
    {
        return Ok(None);
    }
    let Some(mark) = cleanup::verified_journal_metadata_mark(&path) else {
        return Ok(None);
    };
    let Some(bytes) = cleanup::read_if_present(&path)? else {
        return Ok(None);
    };
    if ledger::full_bytes_mark(&bytes) != mark {
        return Ok(None);
    }
    if name == SESSION_TITLE && serde_json::from_slice::<SessionTitle>(&bytes).is_err() {
        return Ok(None);
    }
    if name == SAVED_JOURNAL {
        // inspected: no readable capture manifest proves nothing; keep the marker.
        let Ok(capture) = discard_capture_mark(dir) else {
            return Ok(None);
        };
        // inspected: verified bytes in memory; another value is another capture's.
        if serde_json::from_slice::<Mark>(&bytes).ok() != Some(capture) {
            return Ok(None);
        }
    }
    Ok(Some((mark, bytes)))
}

/// A saved marker left without its proof by an interrupted save, holding
/// exactly this capture's marker bytes, gets its proof (never replaced).
fn complete_saved_marker_proof(path: &Path, mark: &Mark) -> Result<bool> {
    if !cleanup::regular_file(path)? || cleanup::present(&cleanup::journal_proof_path(path))? {
        return Ok(false);
    }
    let Some(bytes) = cleanup::read_if_present(path)? else {
        return Ok(false);
    };
    if bytes != fsutil::json_bytes(path, mark)? {
        return Ok(false);
    }
    match cleanup::record_journal_metadata_mark_checked(
        path,
        None,
        &ledger::full_bytes_mark(&bytes),
    ) {
        Ok(()) => Ok(true),
        Err(Error::AlreadyExists(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

fn ledger_has_saved_capture(store: &ledger::Store, owner: &Owner, mark: &Mark) -> Result<bool> {
    match store.read(owner) {
        Ok(Some(ledger)) => {
            if ledger.saved_capture.as_ref() == Some(mark) {
                return Ok(true);
            }
            if let Some(mid) = ledger.meeting {
                match store.read(&Owner::Meeting(mid)) {
                    Ok(Some(ml)) => Ok(ml.saved_capture.as_ref() == Some(mark)),
                    Ok(None) | Err(Error::Schema(_)) => Ok(false),
                    Err(e) => Err(e),
                }
            } else {
                Ok(false)
            }
        }
        Ok(None) | Err(Error::Schema(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// A kept journal still carries the identity of the capture that finished,
/// either in its saved marker with its matching proof ([`owned_journal_file`])
/// or in its owning journal ledger when the marker name was occupied by an
/// unrelated file. The one completion check for a retained capture.
pub fn retained_journal_is_finished(dir: &Path) -> Result<bool> {
    let mark = discard_capture_mark(dir)?;
    if owned_journal_file(dir, SAVED_JOURNAL)?.is_some() {
        return Ok(true);
    }
    let Some(root) = dir.parent() else {
        return Ok(false);
    };
    let Mark::Capture {
        session, library, ..
    } = &mark
    else {
        return Ok(false);
    };
    let session_owner = Owner::Session(session.clone());
    if let Some(lib_root) = library {
        return ledger_has_saved_capture(
            &ledger::Store::journal(root, lib_root),
            &session_owner,
            &mark,
        );
    }
    let ledger_root = root.join(ledger::JOURNAL_DIR);
    for entry in cleanup::entries(&ledger_root)? {
        let file = entry.path().join(format!("session-{session}.json"));
        if !cleanup::regular_file(&file)? {
            continue;
        }
        match fsutil::read_json::<ledger::Ledger>(&file) {
            Ok(ledger) if ledger.saved_capture.as_ref() == Some(&mark) => return Ok(true),
            Ok(_) | Err(Error::Schema(_) | Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

fn record_saved_capture_in_ledger(
    store: &ledger::Store,
    session_owner: &Owner,
    mark: &Mark,
) -> Result<()> {
    // Without this record the save is unfinished: fail it, never report success.
    let unrecorded = || Error::Service {
        code: "recording_save_unverified",
        message: format!(
            "{} {}",
            crate::activity::FINAL_SAVE_KEPT_CAPTURE,
            crate::activity::FINAL_SAVE_UNRECORDED
        ),
    };
    if store.awaiting_repair(&store.file(session_owner)) {
        return Err(unrecorded());
    }
    let mut ledger = match store.read(session_owner) {
        Ok(Some(ledger)) => ledger,
        Ok(None) => ledger::Ledger::new(session_owner.clone()),
        Err(_) => return Err(unrecorded()),
    };
    if ledger.saved_capture.as_ref() != Some(mark) {
        ledger.saved_capture = Some(mark.clone());
        store.write(&ledger)?;
    }
    Ok(())
}

/// Removes a saved capture only through its local, matching creation record.
/// Otherwise records completion so a later orphan sweep leaves it alone.
/// Returns the paths left in place (empty when the journal was removed).
pub fn finish_saved_journal(
    tx: &crate::library::WriteTx<'_>,
    dir: &Path,
    session: &str,
    meeting: Option<&MeetingId>,
) -> Result<Vec<cleanup::LeftItem>> {
    let root = dir
        .parent()
        .ok_or_else(|| Error::InvalidInput("journal root missing".into()))?;
    if session_dir(root, session)? != dir || discard_fenced(tx.root(), root, session) {
        return Ok(vec![cleanup::LeftItem {
            path: dir.to_owned(),
            reason: cleanup::Left::Unlisted,
        }]);
    }
    let store = ledger::Store::journal(root, tx.root());
    let session_owner = Owner::Session(session.to_owned());
    cleanup::fenced(tx.root(), || {
        let mark = discard_capture_mark(dir)?;
        let adopted = meeting.and_then(|id| {
            store.current_entry(&Owner::Meeting(id.clone()), dir, ledger::Kind::Journal)
        });
        // Only the final meeting's own ledger can authorize the handoff.
        // A session entry alone can still authorize ordinary journal cleanup.
        let listed = adopted
            .as_ref()
            .map(|entry| entry.mark.clone())
            .or_else(|| store.current_mark(&session_owner, dir, ledger::Kind::Journal));
        let mut left_reason = None;
        if listed.as_ref() == Some(&mark) {
            if let (Some(id), Some(approved)) = (
                meeting,
                adopted
                    .filter(|entry| entry.visual_expired.is_none())
                    .and_then(|entry| entry.visual_approval),
            ) {
                ledger::visual::transfer_selected_text(tx, id, dir, &approved)?;
            }
            let mut removal = Removal::new(Target::Session(session.to_owned()), None, dir);
            removal.capture_in(root, dir);
            removal.fence_capture(dir, Some(mark.clone()), None);
            if removal.remove_saved_capture(tx)? {
                return Ok(Vec::new());
            }
            left_reason = removal.left().first().map(|(_, r)| r.clone());
        }
        if discard_capture_mark(dir)? != mark {
            return Err(Error::InvalidInput(
                "the recording journal was replaced".into(),
            ));
        }
        let saved_path = dir.join(SAVED_JOURNAL);
        let saved_proof = cleanup::journal_proof_path(&saved_path);
        let already_marked = owned_journal_file(dir, SAVED_JOURNAL)?.is_some()
            || complete_saved_marker_proof(&saved_path, &mark)?;
        let mut conflicts = Vec::new();
        if !already_marked {
            match cleanup::write_journal_metadata_checked(&saved_path, &mark, None) {
                Ok(_) => {}
                Err(Error::AlreadyExists(_)) => {
                    record_saved_capture_in_ledger(&store, &session_owner, &mark)?;
                    for conflict in [&saved_path, &saved_proof] {
                        if cleanup::present(conflict)? {
                            conflicts.push(cleanup::LeftItem {
                                path: conflict.clone(),
                                reason: cleanup::Left::Unlisted,
                            });
                        }
                    }
                }
                Err(e) => return Err(e),
            }
        }
        let reason = if let Some(reason) = left_reason {
            reason
        } else if journal_is_frozen_legacy(tx.library(), root, session)? {
            cleanup::Left::LegacyAudio
        } else {
            cleanup::Left::Changed
        };
        let mut left = vec![cleanup::LeftItem {
            path: dir.to_owned(),
            reason,
        }];
        left.extend(conflicts);
        Ok(left)
    })
}

/// Finishes the journal folder of a verified saved meeting whose manifest is
/// already gone: removes it only when it is empty and this session's or
/// meeting's journal ledger lists it; anything else stays and is returned.
pub fn finish_manifestless_journal(
    tx: &crate::library::WriteTx<'_>,
    dir: &Path,
    session: &str,
    meeting: &MeetingId,
) -> Result<Vec<cleanup::LeftItem>> {
    let root = dir
        .parent()
        .ok_or_else(|| Error::InvalidInput("journal root missing".into()))?;
    let store = ledger::Store::journal(root, tx.root());
    let listed = session_dir(root, session)? == dir
        && [Owner::Session(session.to_owned()), Owner::Meeting(meeting.clone())]
            .iter()
            .any(|owner| {
                !store.awaiting_repair(&store.file(owner))
                    && matches!(store.read(owner), Ok(Some(ledger)) if {
                        ledger.entries.iter().any(|entry| {
                            entry.kind == ledger::Kind::Journal
                                && store.resolve(entry) == dir
                                && !ledger::is_legacy_entry(&ledger, entry)
                                && matches!(&entry.mark, Mark::Capture { session: s, .. } if s == session)
                        })
                    })
            });
    cleanup::fenced(tx.root(), || {
        if listed && cleanup::entries(dir).is_ok_and(|entries| entries.is_empty()) {
            let mut removal = Removal::new(Target::Session(session.to_owned()), None, dir);
            removal.empty_folder_in(root, dir);
            if removal.remove_saved_capture(tx)? {
                return Ok(Vec::new());
            }
        }
        if !cleanup::present(dir)? {
            return Ok(Vec::new());
        }
        let reason = if journal_is_frozen_legacy(tx.library(), root, session)? {
            cleanup::Left::LegacyAudio
        } else if listed {
            cleanup::Left::Changed
        } else {
            cleanup::Left::Unlisted
        };
        Ok(vec![cleanup::LeftItem {
            path: dir.to_owned(),
            reason,
        }])
    })
}

/// A journal-only intent cannot authorize related jobs or a meeting.
/// Follows a proven `Owner::Session -> Owner::Meeting` adoption when a partial
/// rescue saved a meeting while retaining the capture journal, while failing
/// closed on unreadable or awaiting-repair ledgers and never planning removal
/// of the saved meeting, its audio, or unrelated jobs.
fn plan_journal_only_discard(
    removal: &mut Removal,
    library: &Library,
    journal_root: &Path,
    journal: &Path,
    owner: &Owner,
    resuming: bool,
) {
    let store = ledger::Store::journal(journal_root, library.root());
    let find_matching =
        |target_owner: &Owner| -> Result<Option<(ledger::Ledger, ledger::Entry)>, PathBuf> {
            let file = store.file(target_owner);
            if store.awaiting_repair(&file) {
                return Err(file);
            }
            let listed = match store.read(target_owner) {
                Ok(value) => value,
                Err(_) => return Err(file),
            };
            let Some(ledger) = listed else {
                return Ok(None);
            };
            let Some(entry) = ledger
                .entries
                .iter()
                .find(|entry| {
                    entry.kind == ledger::Kind::Journal && store.resolve(entry) == journal
                })
                .cloned()
            else {
                return Ok(None);
            };
            Ok(Some((ledger, entry)))
        };

    let matched = match find_matching(owner) {
        Ok(Some(found)) => Some(found),
        Err(file) => {
            removal.doubt(file, Doubt::RestoreLedger);
            return;
        }
        Ok(None) => {
            // Partial rescue adopts the journal ledger under Owner::Meeting
            // while recording `meeting: Some(id)` in the library session ledger.
            let lib_store = ledger::Store::library(library.root());
            let lib_file = lib_store.file(owner);
            if lib_store.awaiting_repair(&lib_file) {
                removal.doubt(lib_file, Doubt::RestoreLedger);
                return;
            }
            let meeting_id = match lib_store.read(owner) {
                Ok(Some(session_ledger)) => session_ledger.meeting,
                Ok(None) => None,
                Err(_) => {
                    removal.doubt(lib_file, Doubt::RestoreLedger);
                    return;
                }
            };
            if let Some(meeting_id) = meeting_id {
                match find_matching(&Owner::Meeting(meeting_id)) {
                    Ok(found) => found,
                    Err(file) => {
                        removal.doubt(file, Doubt::RestoreLedger);
                        return;
                    }
                }
            } else {
                None
            }
        }
    };
    let Some((ledger, entry)) = matched else {
        removal.leave(journal, cleanup::Left::LegacyAudio);
        return;
    };
    if ledger::is_legacy_entry(&ledger, &entry) {
        removal.leave(journal, cleanup::Left::LegacyAudio);
        return;
    }
    match ledger::check(&store, &entry) {
        ledger::Check::Matches => {}
        ledger::Check::Changed if resuming => {}
        ledger::Check::Missing | ledger::Check::Changed => {
            removal.leave(journal, cleanup::Left::Changed);
            return;
        }
        ledger::Check::Unreadable(_) => {
            removal.doubt(journal, Doubt::Unreadable);
            return;
        }
    }
    if resuming {
        removal.resumed_capture_in(journal_root, journal);
    } else {
        removal.capture_in(journal_root, journal);
    }
}

impl DiscardIntent {
    fn needs_confirmation(&self) -> bool {
        self.capture.is_none() && self.request_id.is_empty()
    }
}

/// A pending discard cannot give migration ownership of a replacement journal.
pub(crate) fn discard_allows_migration(
    library: &Path,
    root: &Path,
    session: &str,
    mark: &Mark,
) -> Result<bool> {
    if !discard_intent_present(root, session)? {
        return Ok(true);
    }
    let retained = cleanup::pending_entry(library, &Target::Session(session.to_owned()))?
        .is_some_and(|entry| entry.retains_capture());
    Ok(!retained
        && bound_discard(root, session)?
            .is_some_and(|intent| intent.capture.as_ref() == Some(mark)))
}

/// Library bound by a current discard, even if its capture was replaced.
pub fn discard_library(root: &Path, session: &str) -> Result<Option<PathBuf>> {
    Ok(
        match bound_discard(root, session)?.and_then(|intent| intent.capture) {
            Some(Mark::Capture { library, .. }) => library,
            _ => None,
        },
    )
}

/// Sessions with local discard evidence, sorted.
pub fn discard_intents(journal_root: &Path) -> Result<Vec<String>> {
    let dir = journal_root.join(DISCARD_DIR);
    let mut out = BTreeSet::new();
    for entry in cleanup::entries(&dir)? {
        let name = entry.file_name();
        if let Some(id) = name
            .to_str()
            .and_then(|n| n.strip_suffix(".json").or_else(|| n.strip_suffix(".fence")))
            && check_session_id(id).is_ok()
        {
            out.insert(id.to_owned());
        }
    }
    Ok(out.into_iter().collect())
}

pub(crate) type DiscardDigest = [u8; 32];

fn digest_discard(bytes: &[u8]) -> DiscardDigest {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).into()
}

pub(crate) fn discard_digest(journal: &Path, session: &str) -> Result<Option<DiscardDigest>> {
    if let Some(digest) = read_discard_fence(journal, session)? {
        return Ok(Some(digest));
    }
    let path = discard_intent_path(journal, session)?;
    Ok(cleanup::read_if_present(&path)?.map(|bytes| digest_discard(&bytes)))
}

fn discard_fence_path(journal: &Path, session: &str) -> Result<PathBuf> {
    Ok(discard_intent_path(journal, session)?.with_extension("fence"))
}

fn read_discard_fence(journal: &Path, session: &str) -> Result<Option<DiscardDigest>> {
    let path = discard_fence_path(journal, session)?;
    cleanup::read_if_present(&path)?
        .map(|bytes| {
            bytes
                .try_into()
                .map_err(|_| Error::Schema("invalid discard fence".into()))
        })
        .transpose()
}

fn write_discard_fence(journal: &Path, session: &str, digest: &DiscardDigest) -> Result<()> {
    let fence = discard_fence_path(journal, session)?;
    let dir = journal.join(DISCARD_DIR);
    fsutil::create_dir_durable(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| Error::io_at(&dir, e))?;
    }
    fsutil::write_atomic_with_mode(&fence, digest, Some(0o600))
}

/// Preserve an older request's digest before repair can set its list or intent aside.
pub(crate) fn preserve_discard_fence(
    journal: &Path,
    session: &str,
    digest: &DiscardDigest,
) -> Result<()> {
    if !cleanup::present(&discard_fence_path(journal, session)?)? {
        write_discard_fence(journal, session, digest)?;
    }
    Ok(())
}

/// Discard markers still binding in this library. An unreadable marker
/// continues to count unless its absence can be proven.
pub fn active_discard_intents(library: &Path, journal: &Path) -> Result<Vec<String>> {
    Ok(discard_intents(journal)?
        .into_iter()
        .filter(|id| discard_requested(library, journal, id).unwrap_or(true))
        .collect())
}

/// A live intent remains binding unless the shared library acknowledged its dismissal.
pub fn discard_requested(library: &Path, journal_root: &Path, session: &str) -> Result<bool> {
    let (pending, dismissed) = cleanup::discard_status(library, session, journal_root)?;
    discard_from_status(library, journal_root, session, pending, dismissed)
}

/// Recording status can rely on local discard evidence when the shared list is
/// unreadable. Destructive operations must use `discard_requested`.
pub fn discard_fenced(library: &Path, journal_root: &Path, session: &str) -> bool {
    discard_fence_status(library, journal_root, session).unwrap_or(true)
}

fn discard_fence_status(library: &Path, journal_root: &Path, session: &str) -> Result<bool> {
    match cleanup::discard_status(library, session, journal_root) {
        Ok((pending, dismissed)) => {
            discard_from_status(library, journal_root, session, pending, dismissed)
        }
        // Activity reports the list error. The local fence and its receipts still apply.
        Err(_) => discard_from_status(library, journal_root, session, false, Vec::new()),
    }
}

fn discard_from_status(
    library: &Path,
    journal_root: &Path,
    session: &str,
    pending: bool,
    mut dismissed: Vec<Option<DiscardDigest>>,
) -> Result<bool> {
    if pending {
        return Ok(true);
    }
    dismissed.extend(cleanup::discard_dismissals(library, journal_root, session)?);
    if dismissed.is_empty() {
        return discard_intent_present(journal_root, session);
    }
    // Older or unreadable receipts cannot establish whether these bytes
    // are new. Only an explicit fresh discard can replace that receipt.
    if dismissed.contains(&None) {
        return Ok(false);
    }
    Ok(discard_digest(journal_root, session)?
        .is_some_and(|digest| !dismissed.contains(&Some(digest))))
}

/// Whether nothing of the session in `journal_dir` may be queued or
/// published: it has a discard intent or pending request, or its journal manifest is gone
/// (discarded and cleaned up, or already published and removed). Check it
/// under the library lock that also commits the queueing or publication.
/// A manifest or local discard evidence that cannot be looked at blocks. The shared
/// pending list only adds a fence when it supplies a matching discard request.
/// Activity reports a list read failure separately.
pub fn publication_blocked(library_root: &Path, journal_dir: &Path, session_id: &str) -> bool {
    let intent = journal_dir
        .parent()
        .is_some_and(|root| discard_fenced(library_root, root, session_id));
    let manifest = match fs::metadata(journal_dir.join(SESSION_MANIFEST)) {
        Ok(meta) => meta.is_file(), // inspected: metadata already read
        Err(_) => false,            // missing or unknown: blocked
    };
    intent || !manifest
}

/// Tri-state result of checking whether a session journal may be queued or
/// published ([`DiscardStatusBatch::classify_publication`]).
#[derive(Debug)]
pub enum PublicationCheck {
    /// No discard fence is active and the session manifest is present.
    Allowed,
    /// Proven blocked by an active discard fence or an absent/non-file manifest.
    Blocked,
    /// Transient or permission error inspecting local discard evidence or the
    /// manifest; callers must neither publish nor treat the session as gone.
    Uncertain(Error),
}

/// Batched discard-status snapshot that reads `pending.json` once for a whole
/// library/journal sweep while preserving exact per-session local fence and
/// unreadable-list fallback semantics.
pub struct DiscardStatusBatch {
    library_root: PathBuf,
    journal_root: PathBuf,
    statuses: Result<cleanup::DiscardStatusMap>,
}

impl DiscardStatusBatch {
    /// Loads `pending.json` once for `(library_root, journal_root)`.
    pub fn load(library_root: &Path, journal_root: &Path) -> Self {
        Self {
            library_root: library_root.to_owned(),
            journal_root: journal_root.to_owned(),
            statuses: cleanup::discard_status_map(library_root, journal_root),
        }
    }

    /// Batched equivalent of [`discard_requested`].
    pub fn discard_requested(&self, session: &str) -> Result<bool> {
        let map = match &self.statuses {
            Ok(map) => map,
            Err(error) => return Err(error.copy_for_lookup()),
        };
        let (pending, dismissed) = match map.get(session) {
            Some((pending, dismissed)) => (*pending, dismissed.clone()),
            None => (false, Vec::new()),
        };
        discard_from_status(
            &self.library_root,
            &self.journal_root,
            session,
            pending,
            dismissed,
        )
    }

    /// Batched equivalent of [`discard_fenced`], preserving its exact local
    /// discard-evidence fallback when `pending.json` could not be read.
    pub fn discard_fenced(&self, session: &str) -> bool {
        self.discard_fence_status(session).unwrap_or(true)
    }

    fn discard_fence_status(&self, session: &str) -> Result<bool> {
        match &self.statuses {
            Ok(_) => self.discard_requested(session),
            Err(_) => discard_from_status(
                &self.library_root,
                &self.journal_root,
                session,
                false,
                Vec::new(),
            ),
        }
    }

    /// Classifies whether `journal_dir` for `session_id` may be queued or
    /// published, distinguishing proven blocks from transient inspection errors.
    pub fn classify_publication(&self, journal_dir: &Path, session_id: &str) -> PublicationCheck {
        let discard_result = match journal_dir.parent() {
            Some(root) if root == self.journal_root => self.discard_fence_status(session_id),
            Some(root) => discard_fence_status(&self.library_root, root, session_id),
            None => Ok(false),
        };
        match discard_result {
            Ok(true) => return PublicationCheck::Blocked,
            Err(error) => return PublicationCheck::Uncertain(error),
            Ok(false) => {}
        }
        let path = journal_dir.join(SESSION_MANIFEST);
        match fs::metadata(&path) {
            // inspected: metadata already read
            Ok(meta) if meta.is_file() => PublicationCheck::Allowed,
            Ok(_) => PublicationCheck::Blocked,
            Err(error) if error.kind() == ErrorKind::NotFound => PublicationCheck::Blocked,
            Err(error) => PublicationCheck::Uncertain(Error::io_at(&path, error)),
        }
    }

    /// Batched equivalent of [`publication_blocked`].
    pub fn publication_blocked(&self, journal_dir: &Path, session_id: &str) -> bool {
        !matches!(
            self.classify_publication(journal_dir, session_id),
            PublicationCheck::Allowed
        )
    }
}

/// [`publication_blocked`] as the `recording_discarded` error.
pub fn check_publication(library_root: &Path, journal_dir: &Path, session_id: &str) -> Result<()> {
    if publication_blocked(library_root, journal_dir, session_id) {
        return Err(discarded(session_id));
    }
    Ok(())
}

/// Meetings published from recording `session_id` (provisional or final),
/// for a caller holding the library lock. Every meeting folder a record job
/// creates is named from its journal's start minute (UTC,
/// `YYYY/MM/YYYY-MM-DD-HHMM…`), so while the journal under `journal_root`
/// identifies the capture, only that minute's folders are read, checking
/// the source ID and exact capture start. After the journal or its
/// manifest is removed, only the final job's recorded meeting ID and journal path can link it.
pub fn session_meetings(
    lib: &Library,
    journal_root: &Path,
    session_id: &str,
) -> Result<Vec<Meeting>> {
    let journal = session_dir(journal_root, session_id)?;
    if !journal_manifest_present(&journal)? {
        return Ok(published_session_meeting(lib, &journal, session_id)?
            .into_iter()
            .collect());
    }
    let Some(started) = library_journal_start(lib.root(), &journal, session_id)? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let month = lib
        .root()
        .join(started.format("%Y").to_string())
        .join(started.format("%m").to_string());
    let minute = start_minute(&started);
    for name in file_names(&month)? {
        let dir = month.join(&name);
        if !name.starts_with(&minute) || !cleanup::present(&dir.join(crate::paths::MEETING_JSON))? {
            continue;
        }
        if let Some(meeting) = session_candidate(lib, &dir, session_id)?
            && meeting.started_at == started
            && crate::library::is_meeting_home(&dir, &meeting.id)
            && !out.iter().any(|m: &Meeting| m.id == meeting.id)
        {
            out.push(meeting);
        }
    }
    Ok(out)
}

/// Batched equivalent of [`session_meetings`] across `sessions`: opens the
/// queue and scans the meeting tree at most once for journal-less sessions,
/// lists each calendar month at most once (reusing [`TolerantMeetingLookup`]
/// month listings in mixed batches), reads each candidate folder at most once
/// via a shared [`MeetingCandidateCache`], and parses damaged `meeting.json`
/// ownership fields once per candidate folder.
pub fn session_meetings_batch(
    lib: &Library,
    journal_root: &Path,
    sessions: &[String],
) -> HashMap<String, Result<Vec<Meeting>>> {
    let mut out: HashMap<String, Result<Vec<Meeting>>> = HashMap::with_capacity(sessions.len());
    if sessions.is_empty() {
        return out;
    }

    let mut journal_less: Vec<(String, PathBuf)> = Vec::new();
    let mut journal_backed: Vec<(String, DateTime<chrono::Utc>)> = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();

    for session_id in sessions {
        if !seen.insert(session_id.as_str()) {
            continue;
        }
        let journal = match session_dir(journal_root, session_id) {
            Ok(dir) => dir,
            Err(error) => {
                out.insert(session_id.clone(), Err(error));
                continue;
            }
        };
        match journal_manifest_present(&journal) {
            Ok(false) => journal_less.push((session_id.clone(), journal)),
            Ok(true) => match library_journal_start(lib.root(), &journal, session_id) {
                Ok(Some(started)) => journal_backed.push((session_id.clone(), started)),
                Ok(None) => {
                    out.insert(session_id.clone(), Ok(Vec::new()));
                }
                Err(error) => {
                    out.insert(session_id.clone(), Err(error));
                }
            },
            Err(error) => {
                out.insert(session_id.clone(), Err(error));
            }
        }
    }

    let mut candidate_cache = MeetingCandidateCache::new();
    let mut tolerant_lookup: Option<TolerantMeetingLookup<'_>> = None;

    if !journal_less.is_empty() {
        match Queue::open_existing(lib.root()) {
            Ok(Some(queue)) => match lib.meeting_lookup_tolerant() {
                Ok(lookup) => {
                    for (session_id, journal) in &journal_less {
                        let res = published_session_meeting_cached(
                            lib,
                            &queue,
                            &lookup,
                            journal,
                            session_id,
                            &mut candidate_cache,
                        )
                        .map(|found| found.into_iter().collect());
                        out.insert(session_id.clone(), res);
                    }
                    tolerant_lookup = Some(lookup);
                }
                Err(error) => {
                    for (session_id, _) in &journal_less {
                        out.insert(session_id.clone(), Err(error.copy_for_lookup()));
                    }
                }
            },
            Ok(None) => {
                for (session_id, _) in &journal_less {
                    out.insert(session_id.clone(), Ok(Vec::new()));
                }
            }
            Err(error) => {
                for (session_id, _) in &journal_less {
                    out.insert(session_id.clone(), Err(error.copy_for_lookup()));
                }
            }
        }
    }

    if journal_backed.is_empty() {
        return out;
    }

    type MinuteBuckets = BTreeMap<String, Vec<(String, DateTime<chrono::Utc>)>>;
    let mut by_month: BTreeMap<(String, String), MinuteBuckets> = BTreeMap::new();
    for (session_id, started) in journal_backed {
        let year = started.format("%Y").to_string();
        let month = started.format("%m").to_string();
        let minute = start_minute(&started);
        by_month
            .entry((year, month))
            .or_default()
            .entry(minute)
            .or_default()
            .push((session_id, started));
    }

    for ((year, month), minutes) in by_month {
        let month_dir = lib.root().join(&year).join(&month);
        let names = match &tolerant_lookup {
            Some(lookup) => lookup.month_names(&year, &month),
            None => file_names(&month_dir),
        };
        let names = match names {
            Ok(names) => names,
            Err(error) => {
                for bucket in minutes.into_values() {
                    for (session_id, _) in bucket {
                        out.insert(session_id, Err(error.copy_for_lookup()));
                    }
                }
                continue;
            }
        };

        for (minute, bucket) in minutes {
            let mut readable_by_key: HashMap<(String, DateTime<chrono::Utc>), Vec<Meeting>> =
                HashMap::new();
            let mut damaged_for_session: HashMap<String, Arc<Error>> = HashMap::new();
            let mut ambiguous_damaged: Option<Arc<Error>> = None;

            let start = names.partition_point(|n| n.as_str() < minute.as_str());
            for name in names[start..].iter().take_while(|n| n.starts_with(&minute)) {
                let dir = month_dir.join(name);
                let meeting_json = dir.join(crate::paths::MEETING_JSON);
                match cleanup::present(&meeting_json) {
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(error) => {
                        if ambiguous_damaged.is_none() {
                            ambiguous_damaged = Some(Arc::new(error));
                        }
                        continue;
                    }
                }

                if matches!(
                    candidate_cache.entries.get(&dir),
                    None | Some(CachedCandidate::NotRegularFile)
                ) {
                    let loaded = match lib.load_meeting_at(&dir) {
                        Ok(meeting) => CachedCandidate::Loaded(Box::new(meeting)),
                        Err(error) => CachedCandidate::LoadError(Arc::new(error)),
                    };
                    candidate_cache.entries.insert(dir.clone(), loaded);
                }

                match candidate_cache.entries.get(&dir) {
                    Some(CachedCandidate::Loaded(meeting)) => {
                        if let Some(owner_session) = recording_session(meeting)
                            && crate::library::is_meeting_home(&dir, &meeting.id)
                        {
                            let list = readable_by_key
                                .entry((owner_session.to_owned(), meeting.started_at.to_utc()))
                                .or_default();
                            if !list.iter().any(|existing| existing.id == meeting.id) {
                                list.push((**meeting).clone());
                            }
                        }
                    }
                    Some(CachedCandidate::Absent | CachedCandidate::NotRegularFile) | None => {}
                    Some(CachedCandidate::LoadError(stored_err)) => {
                        match cleanup::read_if_present(&meeting_json) {
                            Ok(None) => {}
                            Ok(Some(bytes)) => {
                                match cleanup::damaged_meeting_owner_fields(&bytes) {
                                    DamagedMeetingOwner::Other => {}
                                    DamagedMeetingOwner::Session(owner_session) => {
                                        damaged_for_session
                                            .entry(owner_session)
                                            .or_insert_with(|| Arc::clone(stored_err));
                                    }
                                    DamagedMeetingOwner::Unknown => {
                                        if ambiguous_damaged.is_none() {
                                            ambiguous_damaged = Some(Arc::clone(stored_err));
                                        }
                                    }
                                }
                            }
                            Err(_) => {
                                if ambiguous_damaged.is_none() {
                                    ambiguous_damaged = Some(Arc::clone(stored_err));
                                }
                            }
                        }
                    }
                }
            }

            for (session_id, started) in bucket {
                if let Some(error) = damaged_for_session.get(&session_id) {
                    out.insert(session_id, Err(error.copy_for_lookup()));
                } else if let Some(error) = &ambiguous_damaged {
                    out.insert(session_id, Err(error.copy_for_lookup()));
                } else {
                    #[allow(clippy::manual_unwrap_or_default)]
                    let found = match readable_by_key.remove(&(session_id.clone(), started)) {
                        Some(found) => found,
                        None => Vec::new(),
                    };
                    out.insert(session_id, Ok(found));
                }
            }
        }
    }

    out
}

fn published_session_meeting_with(
    lib: &Library,
    queue: &Queue,
    journal: &Path,
    session_id: &str,
    load: impl FnOnce(&MeetingId) -> Result<Meeting>,
) -> Result<Option<Meeting>> {
    let final_job = JobId::for_key(crate::queue::RECORD_FINAL_KIND, session_id);
    match queue.get(&final_job) {
        Ok(job) if lib.matches_recording_job_journal(&job, session_id, journal) => {}
        Ok(_) | Err(Error::NotFound(_)) => return Ok(None),
        Err(e) => return Err(e),
    }
    let Some(id) = queue.recorded_meeting_id(&final_job)? else {
        return Ok(None);
    };
    match load(&id) {
        Ok(meeting) => Ok((recording_session(&meeting) == Some(session_id)
            && meeting.processing.status == ProcessingStatus::Done)
            .then_some(meeting)),
        Err(Error::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The saved meeting explicitly bound to this journal by the final job.
/// The caller holds the library write lock.
pub fn published_session_meeting(
    lib: &Library,
    journal: &Path,
    session_id: &str,
) -> Result<Option<Meeting>> {
    let Some(queue) = Queue::open_existing(lib.root())? else {
        return Ok(None);
    };
    published_session_meeting_with(lib, &queue, journal, session_id, |id| lib.load_meeting(id))
}

/// Batched equivalent of [`published_session_meeting`] reusing an already-opened
/// [`Queue`] and [`TolerantMeetingLookup`].
pub fn published_session_meeting_in(
    lib: &Library,
    queue: &Queue,
    meetings: &TolerantMeetingLookup<'_>,
    journal: &Path,
    session_id: &str,
) -> Result<Option<Meeting>> {
    published_session_meeting_with(lib, queue, journal, session_id, |id| meetings.load(id))
}

/// [`published_session_meeting_in`] backed by a shared [`MeetingCandidateCache`]
/// so candidate folders are read at most once across mixed batches.
pub fn published_session_meeting_cached(
    lib: &Library,
    queue: &Queue,
    meetings: &TolerantMeetingLookup<'_>,
    journal: &Path,
    session_id: &str,
    cache: &mut MeetingCandidateCache,
) -> Result<Option<Meeting>> {
    published_session_meeting_with(lib, queue, journal, session_id, |id| {
        meetings.load_cached(id, cache)
    })
}

/// The meeting in folder `dir` when it is recording `session_id`'s, through
/// the one ownership rule ([`cleanup::readable_meeting_owner`] for a file
/// that reads, [`cleanup::damaged_meeting_owner`] for one that does not).
/// A file that cannot be read but may be the session's fails the lookup, as
/// the record job's publication does.
fn session_candidate(lib: &Library, dir: &Path, session_id: &str) -> Result<Option<Meeting>> {
    let error = match lib.load_meeting_at(dir) {
        Ok(meeting) => {
            return Ok(cleanup::readable_meeting_owner(&meeting, session_id)
                .names_target()
                .then_some(meeting));
        }
        Err(e) => e,
    };
    let path = dir.join(crate::paths::MEETING_JSON);
    let owner = match cleanup::read_if_present(&path) {
        // Gone since the listing: nothing to find.
        Ok(None) => return Ok(None),
        Ok(Some(bytes)) => cleanup::damaged_meeting_owner(&bytes, session_id),
        Err(_) => cleanup::Ownership::from_evidence(false, false),
    };
    if owner.may_be_mine() {
        Err(error)
    } else {
        Ok(None)
    }
}

/// Capture identity as written in the manifest. A foreign library is an
/// explicit non-match. An existing journal without identity, behind a symlink,
/// or holding a non-regular manifest needs repair.
pub(crate) fn library_journal_start(
    library: &Path,
    dir: &Path,
    session_id: &str,
) -> Result<Option<DateTime<chrono::Utc>>> {
    journal_start_in_state(library, dir, session_id, None)
}

fn journal_start_in_state(
    library: &Path,
    dir: &Path,
    session_id: &str,
    state: Option<&str>,
) -> Result<Option<DateTime<chrono::Utc>>> {
    if let Some(parent) = dir.parent() {
        let Some(parent_store) = cleanup::StoreRoot::open(parent)? else {
            return Ok(None);
        };
        match parent_store.recheck(dir, fs::Metadata::is_dir) {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(None),
            Err((bad, why)) => return Err(cleanup::unproven(&bad, why.words())),
        }
    }
    let Some(store) = cleanup::StoreRoot::open(dir)? else {
        return Ok(None);
    };
    let path = dir.join(SESSION_MANIFEST);
    let Some(bytes) = store.read_regular_file_optional(&path)? else {
        return Err(cleanup::unproven(&path, "the capture manifest is missing"));
    };
    let manifest: ManifestStart =
        serde_json::from_slice(&bytes).map_err(|e| cleanup::unproven(&path, e))?;
    // Both the state and the start must come from the same manifest.
    if let Some(expected) = state
        && !matches!(serde_json::from_slice::<ManifestOwner>(&bytes), Ok(m) if m.state == expected)
    {
        return Ok(None);
    }
    let recorded = manifest
        .meta
        .library_root
        .ok_or_else(|| cleanup::unproven(&path, "the capture manifest has no library identity"))?;
    let root = library
        .canonicalize()
        .map_err(|e| Error::io_at(library, e))?;
    if manifest.session_id != session_id {
        return Err(cleanup::unproven(
            &path,
            "the capture manifest names another session",
        ));
    }
    Ok((recorded == root).then_some(manifest.started_at))
}

/// The user must confirm a selection during the original recording.
pub(crate) fn active_capture_matches(
    library: &Path,
    dir: &Path,
    session: &str,
    started_at: DateTime<FixedOffset>,
) -> Result<bool> {
    Ok(
        journal_start_in_state(library, dir, session, Some("recording"))?
            .is_some_and(|start| start == started_at),
    )
}

/// A selection may leave its original journal only after capture stops.
pub(crate) fn stopped_capture_matches(
    library: &Path,
    dir: &Path,
    session: &str,
    started_at: DateTime<FixedOffset>,
) -> Result<bool> {
    Ok(
        journal_start_in_state(library, dir, session, Some("stopped"))?
            .is_some_and(|start| start == started_at),
    )
}

/// The start minute meeting folder names begin with (`%Y-%m-%d-%H%M`).
fn start_minute(started: &DateTime<chrono::Utc>) -> String {
    started.format("%Y-%m-%d-%H%M").to_string()
}

// ---- titles ----

/// A provisional title edit follows the library ledger's publishing job.
/// Both the manifest and the journal ledger can be copied to another profile.
fn provisional_title_meeting(
    lib: &Library,
    journal: &Path,
    session: &str,
    started: DateTime<chrono::Utc>,
) -> Result<Option<Meeting>> {
    let library = ledger::Store::library(lib.root());
    let owner = Owner::Session(session.to_owned());
    let Some(id) = library.read(&owner)?.and_then(|l| l.meeting) else {
        return Ok(None);
    };
    let Some(queue) = Queue::open_existing(lib.root())? else {
        return Ok(None);
    };
    for entry in library
        .read(&Owner::Meeting(id.clone()))?
        .into_iter()
        .flat_map(|l| l.entries)
    {
        let ledger::Mark::Job {
            id: job,
            journal: Some(path),
        } = entry.mark
        else {
            continue;
        };
        let job = JobId::parse(&job)?;
        match queue.get(&job) {
            Ok(record)
                if record.recording_journal(session) == Some(path.as_path())
                    && lib.matches_recording_job_journal(&record, session, journal)
                    && queue.recorded_meeting_id(&job)?.as_ref() == Some(&id) => {}
            Ok(_) | Err(Error::NotFound(_)) => continue,
            Err(e) => return Err(e),
        }
        return match lib.load_meeting(&id) {
            Ok(meeting) => Ok((meeting.started_at == started
                && recording_session(&meeting) == Some(session)
                && meeting.processing.status == ProcessingStatus::Provisional)
                .then_some(meeting)),
            Err(Error::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        };
    }
    Ok(None)
}

/// What [`set_meeting_title`] did.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TitleOutcome {
    pub meeting_id: MeetingId,
    pub title: String,
    /// The recording session whose title sidecar was updated too (a
    /// provisional meeting of a recording not yet saved): tell the daemon
    /// (`record.title`) so its panel follows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Renames a meeting as the user's explicit choice ([`ops::set_title`]).
/// For the provisional meeting of a recording not yet saved, the session's
/// title sidecar is updated in the same write, so the final publication
/// keeps this title unless a later edit replaces it.
pub fn set_meeting_title(
    lib: &Library,
    journal_root: &Path,
    id: &MeetingId,
    title: &str,
) -> Result<TitleOutcome> {
    set_meeting_title_checked(lib, journal_root, id, title, || Ok(()))
}

/// [`set_meeting_title`] with cancellation/admission checked inside its
/// canonical write transaction, including the recording's title sidecar.
pub fn set_meeting_title_checked(
    lib: &Library,
    journal_root: &Path,
    id: &MeetingId,
    title: &str,
    check: impl FnOnce() -> Result<()>,
) -> Result<TitleOutcome> {
    set_meeting_title_with_history_checked(lib, journal_root, id, title, check)
        .map(|(outcome, _)| outcome)
}

/// Return the exact title fields replaced and saved by this write. A subsequent
/// reader could already see a different writer's title.
pub fn set_meeting_title_with_history_checked(
    lib: &Library,
    journal_root: &Path,
    id: &MeetingId,
    title: &str,
    check: impl FnOnce() -> Result<()>,
) -> Result<(TitleOutcome, [MeetingTitle; 2])> {
    let title = ops::validate_title(title)?;
    ops::with_index_checked(lib, check, |tx, index| {
        let before = tx.load_meeting(id)?;
        if before.processing.status != ProcessingStatus::Done {
            require_local_recording(tx.library(), &Owner::Meeting(id.clone()), None, None)?;
        }
        let before = MeetingTitle::from(&before);
        let meeting = ops::set_title(tx, index, id, &title)?;
        let mut session_id = None;
        if meeting.processing.status != ProcessingStatus::Done
            && let Some(session) = recording_session(&meeting)
        {
            let dir = session_dir(journal_root, session)?;
            if let Some(at) = library_journal_start(tx.root(), &dir, session)?
                && !publication_blocked(tx.root(), &dir, session)
                && provisional_title_meeting(tx.library(), &dir, session, at)?
                    .is_some_and(|bound| bound.id == meeting.id)
            {
                write_session_title(
                    &dir,
                    &SessionTitle {
                        title: title.clone(),
                        set_at: meeting.title_set_at.unwrap_or_else(schema::now),
                    },
                )?;
                session_id = Some(session.to_owned());
            }
        }
        let history = [before, MeetingTitle::from(&meeting)];
        Ok((
            TitleOutcome {
                meeting_id: meeting.id,
                title,
                session_id,
            },
            history,
        ))
    })
}

/// The canonical title fields, before display fallbacks or a new user edit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeetingTitle {
    pub text: Option<String>,
    pub source: Option<schema::TitleSource>,
    pub set_at: Option<DateTime<FixedOffset>>,
}

impl From<&Meeting> for MeetingTitle {
    fn from(meeting: &Meeting) -> Self {
        Self {
            text: meeting.title.clone(),
            source: meeting.title_source,
            set_at: meeting.title_set_at,
        }
    }
}

/// Replays a title edit, preserving the original provenance and timestamp.
/// A provisional recording's user-title sidecar must match before the
/// library lock is released, so final publication sees the restored title.
pub fn restore_meeting_title_checked(
    lib: &Library,
    journal_root: &Path,
    id: &MeetingId,
    title: &MeetingTitle,
    check: impl FnOnce() -> Result<()>,
) -> Result<MeetingTitle> {
    ops::with_index_checked(lib, check, |tx, index| {
        let mut meeting = tx.library().load_meeting(id)?;
        if meeting.processing.status != ProcessingStatus::Done {
            require_local_recording(tx.library(), &Owner::Meeting(id.clone()), None, None)?;
        }
        if meeting.processing.status != ProcessingStatus::Done
            && let Some(session) = recording_session(&meeting)
        {
            let dir = session_dir(journal_root, session)?;
            if let Some(at) = library_journal_start(tx.root(), &dir, session)?
                && !publication_blocked(tx.root(), &dir, session)
                && provisional_title_meeting(tx.library(), &dir, session, at)?
                    .is_some_and(|bound| bound.id == meeting.id)
            {
                if let (Some(schema::TitleSource::User), Some(text), Some(set_at)) =
                    (title.source, &title.text, title.set_at)
                {
                    // The fence already checked the latest title under the
                    // lock. An Undo can intentionally restore an older edit.
                    replace_session_title(
                        &dir,
                        &SessionTitle {
                            title: text.clone(),
                            set_at,
                        },
                    )?;
                } else if cleanup::present(&dir.join(SESSION_TITLE))? {
                    let path = dir.join(SESSION_TITLE);
                    let proof = cleanup::journal_proof_path(&path);
                    let (Some((mark, _)), Some(store)) = (
                        owned_journal_file(&dir, SESSION_TITLE)?,
                        cleanup::StoreRoot::open(&dir)?,
                    ) else {
                        return Err(ledger::write_conflict(&path));
                    };
                    if !store.remove_file(&path, &mark)? {
                        return Err(ledger::write_conflict(&path));
                    }
                    store.remove_file(&proof, &cleanup::journal_proof_mark(&proof, &mark)?)?;
                    fsutil::sync_dir(&dir)?;
                }
            }
        }
        meeting.title.clone_from(&title.text);
        meeting.title_source = title.source;
        meeting.title_set_at = title.set_at;
        meeting.updated_at = schema::now();
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)?;
        Ok(MeetingTitle::from(&meeting))
    })
}

/// What [`set_session_title`] did.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SessionTitleOutcome {
    /// The sidecar holds the title; `meeting_id` is the provisional meeting
    /// renamed with it, if any.
    Saved {
        session_id: String,
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        meeting_id: Option<MeetingId>,
    },
    /// The recording was saved already: rename the meeting instead.
    AlreadyPublished { meeting_id: MeetingId },
}

/// Sets the user title of a recording session that is capturing or stopped
/// but not yet saved, under the library lock: the sidecar and any
/// provisional meeting of the session. `verify` runs under the lock before
/// anything changes and must refuse a session the caller does not own (the
/// daemon checks it is the active or a stopped session). A session already
/// published answers `already_published`; a discarded or unknown one is
/// `stale_session`.
pub fn set_session_title(
    lib: &Library,
    journal_root: &Path,
    session_id: &str,
    title: &str,
    verify: impl FnOnce() -> Result<()>,
) -> Result<SessionTitleOutcome> {
    let title = ops::validate_title(title)?;
    let dir = session_dir(journal_root, session_id)?;
    ops::with_index(lib, |tx, index| {
        let started = library_journal_start(tx.root(), &dir, session_id)?;
        if (started.is_some() || !cleanup::present(&dir)?)
            && let Some(saved) = published_session_meeting(tx.library(), &dir, session_id)?
            && started.is_none_or(|at| at == saved.started_at)
        {
            return Ok(SessionTitleOutcome::AlreadyPublished {
                meeting_id: saved.id,
            });
        }
        let Some(started) = started else {
            return Err(stale_session(session_id));
        };
        if publication_blocked(tx.root(), &dir, session_id) {
            return Err(stale_session(session_id));
        }
        verify()?;
        let meeting = provisional_title_meeting(tx.library(), &dir, session_id, started)?;
        let at = schema::now();
        write_session_title(
            &dir,
            &SessionTitle {
                title: title.clone(),
                set_at: at,
            },
        )?;
        let mut renamed = None;
        if let Some(mut meeting) = meeting {
            if meeting.offer_user_title(&title, at) {
                meeting.updated_at = schema::now();
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)?;
            }
            renamed = Some(meeting.id);
        }
        Ok(SessionTitleOutcome::Saved {
            session_id: session_id.to_owned(),
            title,
            meeting_id: renamed,
        })
    })
}

// ---- tags ----

/// Applies a recording session's tag changes, already journaled, to the
/// meetings a "Process now" published for it (never a saved final one),
/// under the library lock: additions clear an earlier removal, removals are
/// recorded in `tags_removed`, so the final pass, which keeps the
/// provisional meeting's tags and removals, cannot bring a removed tag back.
/// Returns the meetings changed. The meetings are found as
/// [`session_meetings`] finds them, from the journal under `journal_root`.
pub fn apply_session_tags(
    lib: &Library,
    journal_root: &Path,
    session_id: &str,
    add: &[String],
    remove: &[String],
) -> Result<Vec<MeetingId>> {
    if add.is_empty() && remove.is_empty() {
        return Ok(Vec::new());
    }
    check_session_id(session_id)?;
    ops::with_index(lib, |tx, index| {
        let mut changed = Vec::new();
        for mut meeting in session_meetings(tx.library(), journal_root, session_id)? {
            if meeting.processing.status == ProcessingStatus::Done {
                continue;
            }
            let mut touched = false;
            for tag in add {
                touched |= meeting.add_tag(tag);
            }
            for tag in remove {
                touched |= meeting.remove_tag(tag);
            }
            if touched {
                meeting.updated_at = schema::now();
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)?;
                changed.push(meeting.id);
            }
        }
        Ok(changed)
    })
}

// ---- deletion ----

/// Where deletion finds the journals and caches it may have to clean.
#[derive(Clone, Debug)]
pub struct DeleteOptions {
    /// `<data_dir>/journal` ([`journal_root`]).
    pub journal_root: PathBuf,
    /// The application cache directory (playback caches); `None`: none.
    pub cache_dir: Option<PathBuf>,
}

/// A choice made in the confirmation overrides the preference used for its preview.
#[derive(Clone, Copy, Debug, Default)]
pub struct DeleteActionChoice {
    pub preference: MeetingDeleteActions,
    pub choice: Option<MeetingDeleteActions>,
}

/// Retry consent is bound to the exact actions shown, without storing their text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AdmittedManualActions {
    disposition: MeetingDeleteActions,
    targets: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeleteState {
    /// `--dry-run`: what deleting would do; nothing changed.
    Planned,
    /// Deleted, files included.
    Deleted,
    /// Something listed needs attention ([`DeleteReport::pending`]). A dry
    /// run has no confirmation token until the plan is ready.
    CleanupPending,
}

/// What deleting a meeting removes (or, `planned`, would remove). Person
/// profiles, their other samples and enrollments, referenced originals and
/// separately exported files always stay.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DeleteReport {
    pub meeting_id: MeetingId,
    pub manual_actions: usize,
    /// Both counts stay zero until there is a choice to preview.
    pub manual_actions_to_delete: usize,
    pub manual_actions_to_keep: usize,
    pub manual_actions_disposition: MeetingDeleteActions,
    pub manual_actions_admitted: bool,
    pub manual_actions_changed: bool,
    #[serde(skip)]
    action_targets: BTreeMap<String, String>,
    pub dry_run: bool,
    pub state: DeleteState,
    /// Files and folders removed by this attempt, including a partial commit.
    pub files_removed: usize,
    /// An earlier commit may already have removed items.
    pub deletion_started: bool,
    /// Audio the plan removes, relative to the library folder.
    pub owned_audio: Vec<String>,
    /// The meeting's primary recording, if left in place as legacy audio.
    pub legacy_recording_kept: Option<PathBuf>,
    /// Original files the meeting referenced and this plan keeps.
    pub referenced_originals_kept: Vec<String>,
    /// The owned audio was moved into the library: it is the user's only copy.
    pub moved_original: bool,
    /// Voice samples learned from this meeting (people keep the rest).
    pub voice_samples: usize,
    /// People who lose samples (their profiles stay).
    pub people_affected: usize,
    pub playback_caches: usize,
    /// The meeting's job folders removed with it.
    pub jobs_cancelled: usize,
    /// Why it is pending, in plain words (no names or paths).
    pub cleanup_failures: Vec<String>,
    /// What the deletion leaves where it is: files BroScribe didn't create
    /// for this meeting, changed since, or still used by another meeting.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left_in_place: Vec<cleanup::LeftItem>,
    /// What keeps it pending (would keep it, for a plan): the items, each
    /// with its reason, and the one instruction that lets Try again go on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_confirmation: Option<String>,
}

/// `.deleting/<meeting>.json`, written by versions before the one removal
/// operation: a committed deletion whose files may remain. It supplies
/// evidence for an ordinary pending entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct DeletionMarker {
    meeting_id: MeetingId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    owns_journal: bool,
    #[serde(default)]
    recording_sha256: Vec<String>,
    #[serde(default)]
    revoked: Vec<JobId>,
    #[serde(default)]
    finished: Vec<JobId>,
    #[serde(default)]
    cache_dir: Option<PathBuf>,
    journal_root: PathBuf,
    created_at: DateTime<FixedOffset>,
}

/// `people/<id>/` folders (with or without `person.md`), sorted.
pub(crate) fn person_ids(lib: &Library) -> Result<Vec<PersonId>> {
    let mut ids = Vec::new();
    for entry in cleanup::entries(&lib.people_dir())? {
        let name = entry.file_name();
        // inspected: a folder name, not I/O
        if let Some(id) = name.to_str().and_then(|n| PersonId::parse(n).ok()) {
            ids.push(id);
        }
    }
    ids.sort();
    Ok(ids)
}

/// What a removal in this profile plans from: the library's ledgers and
/// this profile's for the library, built first for what is older than
/// ledgers ([`ledger::migrate_profile`]).
pub fn stores(lib: &Library, cache_dir: Option<&Path>, journal_root: Option<&Path>) -> Stores {
    Stores::of(lib.root(), cache_dir, journal_root).migrate_profile(lib)
}

/// The completed ledger for an older meeting that still needs migration.
fn fallback(lib: &Library, dir: &Path, meeting: &Meeting, removal: &mut Removal) -> Option<Ledger> {
    match ledger::migrated_ledger(lib, dir, meeting) {
        Ok(ledger) => ledger,
        Err(error) => {
            removal.failed(&error, dir);
            None
        }
    }
}

/// Why a capture journal listed for a meeting must stay: it still records,
/// or the meeting is not saved yet.
fn meeting_journal_hold(saved: bool) -> impl Fn(&Path, &str) -> Option<Doubt> {
    move |dir, session| match journal_capture(dir, session) {
        JournalCapture::Recording { .. } => Some(Doubt::RecordingInUse),
        JournalCapture::Stopped if !saved => Some(Doubt::RecordingInUse),
        JournalCapture::Unreadable => Some(Doubt::Damaged),
        _ => None,
    }
}

/// Whether capture `session` of `meeting` (folder `dir`) is proven finished:
/// its journal carries the saved marker, or the meeting's published
/// recording is there with its creation mark and full digest. Any doubt
/// reads as not proven.
fn capture_proven_finished(
    stores: &Stores,
    dir: &Path,
    meeting: &Meeting,
    journal: &Path,
    session: &str,
) -> bool {
    if retained_journal_is_finished(journal).unwrap_or(false) {
        return true;
    }
    let (Some(recording), Some(path)) = (&meeting.recording, owned_recording_file(dir, meeting))
    else {
        return false;
    };
    recording_session(meeting) == Some(session)
        && recording.state == schema::RecordingState::Available
        && stores
            .library
            .current_mark(
                &Owner::Meeting(meeting.id.clone()),
                &path,
                ledger::Kind::Recording,
            )
            // inspected: ledger mark kind, not file-system metadata
            .is_some_and(|mark| mark.is_file())
        && cleanup::regular_file(&path).unwrap_or(false)
        && learning::hash_file(&path)
            .is_ok_and(|digest| digest.is_some_and(|d| schema::hex(&d) == recording.sha256))
}

/// A saved playback item is only this profile's obligation when it is in
/// this profile's playback directory.
pub fn foreign_playback_cache(path: &Path, cache_dir: Option<&Path>) -> bool {
    let playback = if path.ends_with(PLAYBACK_CACHE_DIR) {
        Some(path)
    } else {
        path.parent()
            .filter(|dir| dir.ends_with(PLAYBACK_CACHE_DIR))
    };
    playback.is_some_and(|dir| {
        cache_dir.is_none_or(|cache| {
            cleanup::path_identity(dir) != cleanup::path_identity(&cache.join(PLAYBACK_CACHE_DIR))
        })
    })
}

#[cfg(test)]
#[test]
fn r31_sweep_recognizes_an_alias_of_its_own_playback_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = tmp.path().join("cache");
    let playback = cache.join(PLAYBACK_CACHE_DIR);
    std::fs::create_dir_all(&playback).unwrap();
    let alias = cache.join("../cache").join(PLAYBACK_CACHE_DIR);

    assert!(!foreign_playback_cache(&alias, Some(&cache)));
    assert!(!foreign_playback_cache(
        &alias.join("test.wav"),
        Some(&cache)
    ));
    assert!(foreign_playback_cache(
        &alias,
        Some(&tmp.path().join("other"))
    ));
}

/// The recording file inside the meeting folder `dir`, for owned recordings
/// with a plain relative path (never an absolute path or one leaving the
/// folder; a reference is never the library's).
pub fn owned_recording_file(dir: &Path, meeting: &Meeting) -> Option<PathBuf> {
    let rec = meeting.recording.as_ref()?;
    if rec.handling == Handling::Reference {
        return None;
    }
    let plain = rec
        .path
        .components()
        .all(|c| matches!(c, Component::Normal(_)));
    if !plain || rec.path.as_os_str().is_empty() {
        return None;
    }
    Some(dir.join(&rec.path))
}

/// Read-only verification of the published recording. A restored copy can
/// match even while marked missing. The creation mark and full digest prove
/// the saved bytes, without granting permission to remove the published file.
pub fn verified_saved_recording<'a>(
    library_root: &Path,
    dir: &Path,
    meeting: &'a Meeting,
) -> Option<&'a schema::Recording> {
    let recording = meeting.recording.as_ref()?;
    let path = owned_recording_file(dir, meeting)?;
    if recording.state == schema::RecordingState::Deleted
        || recording.path.components().count() != 1
        || !ledger::Store::library(library_root)
            .recording_mark_matches(&Owner::Meeting(meeting.id.clone()), &path)
    {
        return None;
    }
    matches!(cleanup::StoreRoot::open(library_root), Ok(Some(root))
        if matches!(root.recording_matches(&path, recording), Ok(true)))
    .then_some(recording)
}

/// A failed local final save has already published the transcript, but its
/// primary file is absent. Only an explicit audio removal may abandon it.
pub fn failed_missing_recording(
    lib: &Library,
    queue: Option<&Queue>,
    dir: &Path,
    meeting: &Meeting,
) -> bool {
    let (Some(queue), Some(session), Some(audio)) = (
        queue,
        recording_session(meeting),
        owned_recording_file(dir, meeting),
    ) else {
        return false;
    };
    if meeting.processing.status != ProcessingStatus::Done
        || !meeting
            .recording
            .as_ref()
            .is_some_and(|recording| recording.state == schema::RecordingState::Missing)
        || cleanup::present_or_unknown(&audio)
    {
        return false;
    }
    let job = JobId::for_key(crate::queue::RECORD_FINAL_KIND, session);
    queue
        .get(&job)
        .is_ok_and(|job| job.state == crate::queue::JobState::Failed && lib.can_run_job(&job))
        && queue
            .recorded_meeting_id(&job)
            .is_ok_and(|id| id.as_ref() == Some(&meeting.id))
}

/// The removal of `meeting`'s recording: what its ledgers list of it
/// ([`Scope::Recording`]) — the recording itself, its playback caches, its
/// capture journal and the staged copies in its job folders — each proven
/// or a doubt. Retention, Delete recording, `retention explain` and the
/// meeting's Why? all plan with it. Unless the person asked to delete it
/// (`DeleteNow`), a stopped capture journal whose session is not proven
/// finished stays, whatever the queue says about its final job.
pub fn plan_recording_removal(
    probe: &dyn ProcessProbe,
    stores: &Stores,
    meeting: &Meeting,
    location: (&Library, &Path),
) -> (Removal, Taken) {
    plan_recording_removal_with_preflight(probe, stores, meeting, location, None)
}

/// Like [`plan_recording_removal`], optionally reusing a hoisted
/// [`crate::library::MeetingUpdatePreflight`] across many meetings (avoids
/// reloading `people/*` and canonicalizing the store root per due meeting).
pub fn plan_recording_removal_with_preflight(
    probe: &dyn ProcessProbe,
    stores: &Stores,
    meeting: &Meeting,
    location: (&Library, &Path),
    preflight: Option<&crate::library::MeetingUpdatePreflight>,
) -> (Removal, Taken) {
    let (lib, dir) = location;
    let mut removal = Removal::new(
        Target::Recording(meeting.id.clone()),
        meeting.title.clone(),
        dir.join(crate::paths::MEETING_JSON),
    );
    let Some(recording) = &meeting.recording else {
        return (removal, Taken::default());
    };
    if meeting.processing.status != ProcessingStatus::Done
        && let Err(error) = require_local_recording(
            lib,
            &Owner::Meeting(meeting.id.clone()),
            None,
            Some(&mut removal),
        )
    {
        let record = dir.join(crate::paths::MEETING_JSON);
        if error.code() == "cleanup_other_profile" {
            removal.doubt(record, Doubt::OtherProfile);
        } else {
            removal.failed(&error, &record);
        }
        return (removal, Taken::default());
    }
    if !meeting.processing.missing_audio_gaps.is_empty()
        && let Some(session) = recording_session(meeting)
    {
        match stores
            .journal
            .as_ref()
            .map(|j| session_dir(j.base(), session))
        {
            Some(Ok(journal_dir)) => match cleanup::present(&journal_dir) {
                Ok(false) => {}
                Ok(true) => {
                    removal.doubt(&journal_dir, Doubt::RecordingInUse);
                    return (removal, Taken::default());
                }
                Err(_) => {
                    removal.doubt(&journal_dir, Doubt::Damaged);
                    return (removal, Taken::default());
                }
            },
            Some(Err(_)) | None => {
                removal.doubt(dir.join(crate::paths::MEETING_JSON), Doubt::RecordingInUse);
                return (removal, Taken::default());
            }
        }
    }
    let saved_hold = meeting_journal_hold(meeting.processing.status == ProcessingStatus::Done);
    let requested = recording.retention_override == Some(schema::RetentionOverride::DeleteNow);
    let hold = |journal: &Path, session: &str| {
        saved_hold(journal, session).or_else(|| {
            (!requested
                && journal_capture(journal, session) == JournalCapture::Stopped
                && !capture_proven_finished(stores, dir, meeting, journal, session))
            .then_some(Doubt::RecordingInUse)
        })
    };
    let fallback = fallback(lib, dir, meeting, &mut removal);
    let taken = ledger::plan_owner(
        stores,
        &Owner::Meeting(meeting.id.clone()),
        Scope::Recording,
        probe,
        &hold,
        fallback,
        Some((dir, meeting)),
        &mut removal,
    );
    report_unlisted_playback(stores, meeting.started_at, &recording.sha256, &mut removal);
    // The file the record names, when no ledger entry took it, stays and
    // is reported.
    if let Some(file) = owned_recording_file(dir, meeting)
        && !removal.lists(&file)
        && !removal.left().iter().any(|(p, _)| *p == file)
        && cleanup::present_or_unknown(&file)
    {
        removal.leave(file, cleanup::Left::Unlisted);
    }
    report_unlisted_meeting_recordings(lib.root(), dir, &mut removal);
    let legacy_only = owned_recording_file(dir, meeting).is_some_and(|file| {
        removal
            .left()
            .iter()
            .any(|(path, reason)| *path == file && *reason == cleanup::Left::LegacyAudio)
    });
    if recording.state != schema::RecordingState::Deleted && !legacy_only {
        match preflight {
            Some(preflight) => {
                lib.preflight_meeting_record_update_with(dir, meeting, &mut removal, preflight);
            }
            None => lib.preflight_meeting_record_update(dir, meeting, &mut removal),
        }
    }
    // Keep the audio recoverable until the meeting and its index are saved.
    removal.order_by(|_| 1);
    (removal, taken)
}

/// Remaining media files or unreadable entries in any folder matching `id`.
/// Returns `Ok(None)` when a calendar branch could not be read, so absence
/// cannot be proved.
pub fn remaining_meeting_recordings(
    lib: &Library,
    id: &MeetingId,
) -> Result<Option<Vec<cleanup::LeftItem>>> {
    let mut skipped = Vec::new();
    let folders = lib.scan_meeting_folders(&mut skipped)?;
    if !skipped.is_empty() {
        return Ok(None);
    }
    let mut items = Vec::new();
    for dir in folders
        .into_iter()
        .filter(|dir| meeting_id_of_folder(dir).as_ref() == Some(id))
    {
        if !scan_meeting_folder_recordings(lib.root(), &dir, |path, reason| {
            items.push(cleanup::LeftItem { path, reason });
        }) {
            items.push(cleanup::LeftItem {
                path: dir,
                reason: cleanup::Left::Unreadable,
            });
        }
    }
    Ok(Some(items))
}

/// Report additional media (or unreadable subfolders) inside this meeting's
/// folder without following links.
fn report_unlisted_meeting_recordings(root: &Path, dir: &Path, removal: &mut Removal) {
    // inspected: missing or inaccessible meeting folder already handled by the caller.
    scan_meeting_folder_recordings(root, dir, |path, reason| {
        if !removal.lists(&path) {
            removal.leave(path, reason);
        }
    });
}

fn scan_meeting_folder_recordings(
    root: &Path,
    dir: &Path,
    mut on_item: impl FnMut(PathBuf, cleanup::Left),
) -> bool {
    // inspected: a report can only inventory accessible, ordinary folders.
    let Ok(Some(root)) = cleanup::StoreRoot::open(root) else {
        return false;
    };
    // inspected: missing and inaccessible meeting folders have no observable files.
    let Ok(Some(resolved)) = root.check(dir, fs::Metadata::is_dir) else {
        return false;
    };
    let relative_path = |path: &Path| {
        let rel = path
            .strip_prefix(&resolved)
            .expect("entry in meeting folder");
        if rel.as_os_str().is_empty() {
            dir.to_path_buf()
        } else {
            dir.join(rel)
        }
    };
    let mut folders = vec![resolved.clone()];
    while let Some(folder) = folders.pop() {
        // inspected: an inaccessible subfolder is reported as unreadable rather than silently skipped.
        let Ok(mut entries) = cleanup::entries(&folder) else {
            on_item(relative_path(&folder), cleanup::Left::Unreadable);
            continue;
        };
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            // inspected: an entry whose type cannot be checked is reported as unreadable.
            let Ok(kind) = entry.file_type() else {
                on_item(relative_path(&path), cleanup::Left::Unreadable);
                continue;
            };
            // inspected: only descend into actual directories.
            if kind.is_dir() {
                folders.push(path);
                continue;
            }
            // inspected: a media link is reported by name without following its target.
            if (kind.is_file() || kind.is_symlink()) && crate::import_files::is_media(&path) {
                on_item(relative_path(&path), cleanup::Left::Unlisted);
            }
        }
    }
    true
}

/// Cache filenames can identify candidates to report when ledger proof is missing.
fn report_unlisted_playback(
    stores: &Stores,
    started_at: DateTime<FixedOffset>,
    sha: &str,
    removal: &mut Removal,
) {
    let Some(cache) = &stores.cache else {
        return;
    };
    // inspected: an invalid recording hash cannot name a cache candidate.
    let Ok(first) = ops::playback_cache_candidate(cache.base(), started_at, sha, 1) else {
        return;
    };
    // inspected: report candidates only in an observable cache store.
    let Ok(Some(root)) = cleanup::StoreRoot::open(cache.base()) else {
        return;
    };
    let legacy = ops::playback_cache_path(cache.base(), sha);
    if !removal.lists(&legacy) && matches!(root.check(&legacy, fs::Metadata::is_file), Ok(Some(_)))
    {
        removal.leave(legacy, cleanup::Left::Unlisted);
    }

    let folder = cache.base().join(PLAYBACK_CACHE_DIR);
    // inspected: report readable names only through a real playback folder.
    let Ok(Some(resolved)) = root.check(&folder, fs::Metadata::is_dir) else {
        return;
    };
    // inspected: this advisory scan only reports names it can see.
    let Ok(entries) = cleanup::entries(&resolved) else {
        return;
    };
    // shortcut: the stamp uses the current time zone; a durable path record would survive zone changes.
    let Some(stem) = first.file_stem().and_then(|stem| stem.to_str()) else {
        return;
    };
    let names: BTreeSet<_> = entries
        .into_iter()
        .map(|entry| entry.file_name())
        .filter(|name| {
            name.to_str().is_some_and(|name| {
                name.starts_with(stem) && ops::is_readable_playback_cache_name(name)
            })
        })
        .collect();
    let reserved = std::cell::LazyCell::new(|| cache.reserved_paths());
    for name in names {
        let path = folder.join(name);
        if !removal.lists(&path)
            && !removal.left().iter().any(|(left, _)| left == &path)
            && matches!(root.check(&path, fs::Metadata::is_file), Ok(Some(_)))
            && !reserved.contains(&path)
        {
            removal.leave(path, cleanup::Left::Unlisted);
        }
    }
}

/// The record change of a meeting deletion, by ID only (a retry after the
/// folder went can still make it): the identity recheck requested first,
/// then the voice samples learned from it, its index rows and vectors.
pub(crate) fn record_meeting_gone(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    id: &MeetingId,
) -> Result<()> {
    let (samples, models) = meeting_samples(tx.library(), id).map_err(|(_, e)| e)?;
    if !models.is_empty() {
        learning::request_all(tx, models)?;
    }
    remove_samples(tx, id, &samples)?;
    index.remove_meeting(tx, id)?;
    index.prune_vectors(tx)?;
    // Its recording is gone with it.
    cleanup::clear_pending(tx, &[Target::Recording(id.clone())])
}

const RETAINED_AUDIO_RECEIPT: &str = ".broscribe-retained-audio.json";

/// Keep evidence beside the audio, so it travels with the folder and
/// disappears when the person removes the folder.
fn record_retained_audio(root: &Path, report: &DeleteReport) -> Result<()> {
    let Some(primary) = report.legacy_recording_kept.as_deref() else {
        return Ok(());
    };
    // inspected: strip_prefix compares paths without accessing the filesystem.
    let Ok(relative) = primary.strip_prefix(root) else {
        return Ok(());
    };
    let dir = root.join(relative.components().take(3).collect::<PathBuf>());
    let receipt = dir.join(RETAINED_AUDIO_RECEIPT);
    if cleanup::present(&receipt)? {
        return Ok(());
    }
    let mut audio = BTreeMap::new();
    for item in &report.left_in_place {
        if item.reason != cleanup::Left::LegacyAudio {
            continue;
        }
        // inspected: strip_prefix compares paths without accessing the filesystem.
        if let Ok(relative) = item.path.strip_prefix(&dir)
            && cleanup::regular_file(&item.path)?
        {
            audio.insert(relative, ledger::file_mark(&item.path)?);
        }
    }
    if !audio.is_empty() {
        fsutil::write_json_atomic(&receipt, &audio)?;
    }
    Ok(())
}

fn contains_only_retained_audio(dir: &Path) -> Result<bool> {
    let receipt = dir.join(RETAINED_AUDIO_RECEIPT);
    if !cleanup::regular_file(&receipt)? {
        return Ok(false);
    }
    let expected = match fsutil::read_json::<BTreeMap<PathBuf, ledger::Mark>>(&receipt) {
        Ok(expected) => expected,
        Err(Error::Schema(_) | Error::NotFound(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    if expected.is_empty() {
        return Ok(false);
    }
    let mut folders = vec![dir.to_owned()];
    while let Some(folder) = folders.pop() {
        for item in cleanup::entries(&folder)? {
            let path = item.path();
            if path == receipt {
                continue;
            }
            let relative = path
                .strip_prefix(dir)
                .expect("folder entry is inside the meeting");
            if let Some(mark) = expected.get(relative) {
                if !cleanup::regular_file(&path)? || ledger::file_mark(&path)? != *mark {
                    return Ok(false);
                }
            } else {
                let file_type = item
                    .file_type()
                    .map_err(|error| Error::io_at(&path, error))?;
                // inspected: the entry's own type, never following a symlink.
                if !file_type.is_dir() || !expected.keys().any(|audio| audio.starts_with(relative))
                {
                    return Ok(false);
                }
                folders.push(path);
            }
        }
    }
    Ok(true)
}

/// Everything deleting meeting `id` removes, decided before anything
/// changes: the plan a dry run renders and a deletion carries out.
fn plan_deletion(
    lib: &Library,
    probe: &dyn ProcessProbe,
    opts: &DeleteOptions,
    id: &MeetingId,
) -> Result<(Removal, DeleteReport)> {
    let acknowledged = legacy_deletion_dismissed(lib.root(), id)?;
    let marker = if acknowledged {
        Ok(None)
    } else {
        read_marker(lib.root(), id)
    };
    let previous = cleanup::pending_entry(lib.root(), &Target::Meeting(id.clone()))?
        .map(|entry| entry.for_profile(lib));
    let mut report = DeleteReport::preview(id);
    report.action_targets = linked_action_targets(lib, id, &crate::manual_actions::load(lib)?)?;
    report.manual_actions = report.action_targets.len();
    if let Some(entry) = previous.as_ref().filter(|e| !e.is_meeting_preview()) {
        let admitted = admitted_manual_actions(entry);
        report.manual_actions_changed = entry.untouched
            && admitted.map_or(report.manual_actions > 0, |a| {
                a.targets != report.action_targets
            });
        if let Some(admitted) = admitted.filter(|_| !report.manual_actions_changed) {
            report.manual_actions_admitted = true;
            report.disposition(admitted.disposition);
            // After a partial removal changed and newly linked actions survive.
            if admitted.disposition == MeetingDeleteActions::Delete {
                report.manual_actions_to_delete = report
                    .action_targets
                    .iter()
                    .filter(|(id, revision)| admitted.deletes(id, revision))
                    .count();
                report.manual_actions_to_keep =
                    report.manual_actions - report.manual_actions_to_delete;
            }
        }
    }
    let mut unpublished = Vec::new();
    let mut folders = meeting_folders(lib, id, &mut unpublished)?;
    if folders.len() > 1 {
        let mut removal = Removal::new(Target::Meeting(id.clone()), None, &folders[0].0);
        if previous.as_ref().is_some_and(|entry| !entry.untouched)
            || !matches!(marker, Ok(None))
            || (!acknowledged && cleanup::present(&staged_path(lib.root(), id))?)
        {
            removal.mark_started();
        }
        for (dir, _) in folders {
            removal.doubt(dir, Doubt::DuplicateMeeting);
        }
        report.describe_removal(lib, &removal);
        return Ok((removal, report));
    }
    let found = folders.pop();
    let dir = found.as_ref().map(|(dir, _)| dir.clone());
    let meeting = found.map(|(_, meeting)| meeting);
    let saved = matches!(&meeting, Some(Ok(m)) if m.processing.status == ProcessingStatus::Done);
    let title = match (&meeting, &marker) {
        (Some(Ok(m)), _) => m.title.clone(),
        (_, Ok(Some(marker))) => marker.title.clone(),
        _ => None,
    };
    let record = dir
        .clone()
        .unwrap_or_else(|| lib.root().join(crate::paths::INDEX_DIR));
    let mut removal = Removal::new(Target::Meeting(id.clone()), title, record);
    let stores = stores(lib, opts.cache_dir.as_deref(), Some(&opts.journal_root));
    let owner = Owner::Meeting(id.clone());
    if !saved {
        require_local_recording(lib, &owner, None, Some(&mut removal))?;
    }
    let fallback = match (&meeting, &dir) {
        (Some(Ok(meeting)), Some(dir)) => fallback(lib, dir, meeting, &mut removal),
        (Some(Err(_)), Some(dir)) => {
            // Confirmation needs a readable record even if the ledger
            // already establishes which path belongs to the meeting.
            let path = if matches!(stores.library.read(&owner), Ok(None)) {
                dir.clone()
            } else {
                dir.join(crate::paths::MEETING_JSON)
            };
            removal.doubt(path, Doubt::RestoreMeeting);
            None
        }
        _ => None,
    };
    let taken = ledger::plan_owner(
        &stores,
        &owner,
        Scope::Everything,
        probe,
        &meeting_journal_hold(saved),
        fallback,
        match (&dir, &meeting) {
            (Some(dir), Some(Ok(meeting))) => Some((dir.as_path(), meeting)),
            _ => None,
        },
        &mut removal,
    );
    if let (Some(Ok(_)), Some(dir)) = (&meeting, &dir)
        && removal.is_proven()
        && !removal.lists(&dir.join(crate::paths::MEETING_JSON))
    {
        removal.doubt(stores.library.file(&owner), Doubt::RestoreLedger);
    }
    if let Some(dir) = &dir
        && removal.is_proven()
        && !removal.lists(dir)
        && !removal.left().iter().any(|(path, _)| path == dir)
    {
        removal.doubt(dir, Doubt::RestoreMeeting);
    }
    if dir.is_none() && removal.is_proven() {
        for folder in &unpublished {
            if !removal.lists(folder)
                && !removal.left().iter().any(|(path, _)| path == folder)
                && !contains_only_retained_audio(folder)?
            {
                removal.doubt(folder, Doubt::RestoreMeeting);
                // Restoring the record alone must never re-mark surviving files as owned.
                removal.doubt(stores.library.file(&owner), Doubt::RestoreLedger);
            }
        }
    }
    report.playback_caches = taken.caches;
    report.jobs_cancelled = taken.jobs;
    match meeting_samples(lib, id) {
        Ok((samples, _)) => {
            report.voice_samples = samples.iter().map(|(_, ids)| ids.len()).sum();
            report.people_affected = samples.len();
        }
        Err((path, e)) => removal.failed(&e, &path),
    }
    let staged = staged_path(lib.root(), id);
    if !acknowledged && cleanup::present(&staged)? {
        removal.mark_started();
        removal.doubt(&staged, Doubt::Legacy);
    }
    let path = marker_path(lib.root(), id);
    let marker_identity = fsutil::stable_path(&path);
    let is_marker = |item: &Path| item == path || fsutil::stable_path(item) == marker_identity;
    match marker {
        Ok(Some(marker)) => {
            removal.mark_started();
            removal.doubt(&path, Doubt::LegacyMarkerRead);
            list_marker_items(lib, probe, &marker, opts.cache_dir.as_deref(), &mut removal)?;
        }
        Err(_) => {
            removal.mark_started();
            removal.doubt(&path, Doubt::RestoreRemovalRecord);
        }
        Ok(None)
            if !acknowledged
                && previous.as_ref().is_some_and(|entry| {
                    entry.items.iter().any(|i| {
                        matches!(i.reason, Doubt::Legacy | Doubt::RestoreRemovalRecord)
                            && is_marker(&i.path)
                    })
                }) =>
        {
            // Older requests used Legacy for unreadable markers too. The
            // missing marker may be the only record of copies elsewhere.
            removal.doubt(&path, Doubt::RestoreRemovalRecord)
        }
        Ok(None) => {}
    }
    if let Some(entry) = &previous {
        if !entry.untouched {
            removal.mark_started();
        }
        let library_identity = fsutil::stable_path(lib.root());
        let is_meeting_folder = |relative: &Path| {
            relative.components().count() == 3
                && meeting_id_of_folder(relative).as_ref() == Some(id)
        };
        for item in &entry.items {
            if item.reason.is_legacy()
                && !is_marker(&item.path)
                && !foreign_playback_cache(&item.path, opts.cache_dir.as_deref())
                && cleanup::present_or_unknown(&item.path)
            {
                removal.mark_started();
                removal.doubt(&item.path, legacy_item_doubt(probe, &item.path));
            }
            // Older requests told the user to move this folder out. Its
            // absence is insufficient to conclude that its copies are gone.
            if dir.is_none()
                && (item.reason == Doubt::RestoreMeeting
                    || matches!(item.reason, Doubt::Unreadable | Doubt::Damaged)
                        && (item
                            .path
                            .strip_prefix(lib.root())
                            .is_ok_and(is_meeting_folder)
                            || fsutil::stable_path(&item.path)
                                .strip_prefix(&library_identity)
                                .is_ok_and(is_meeting_folder)))
            {
                removal.doubt(&item.path, Doubt::RestoreMeeting);
            }
        }
    }
    if dir.is_none() && removal.is_proven() && previous.is_none() && taken.ledgers.is_empty() {
        return Err(Error::NotFound(format!("meeting {id}")));
    }
    taken.order(&mut removal);
    if let Some(dir) = &dir {
        if let Some(Ok(meeting)) = &meeting {
            if let Some(recording) = &meeting.recording {
                report_unlisted_playback(
                    &stores,
                    meeting.started_at,
                    &recording.sha256,
                    &mut removal,
                );
            }
            describe_audio(lib, meeting, dir, &mut removal, &mut report);
        }
        report_unlisted_meeting_recordings(lib.root(), dir, &mut removal);
    } else {
        for folder in &unpublished {
            report_unlisted_meeting_recordings(lib.root(), folder, &mut removal);
        }
        // The derived record can identify candidates for the receipt without giving removal proof.
        if stores.cache.is_some()
            && let [folder] = unpublished.as_slice()
        {
            let markdown = folder.join(crate::paths::MEETING_MD);
            if cleanup::regular_file(&markdown).unwrap_or(false)
                // inspected: unavailable Markdown supplies no cache candidates.
                && let Ok(Some((started_at, sha))) =
                    crate::render::read_meeting_md_playback_key(&markdown, id)
            {
                report_unlisted_playback(&stores, started_at, &sha, &mut removal);
            }
        }
    }
    report.describe_removal(lib, &removal);
    Ok((removal, report))
}

/// The folder of meeting `id` with what reading its `meeting.json` gave:
/// found by the ID its name ends in, so one that does not read is found
/// too (its removal is pending on it).
pub fn meeting_folder(lib: &Library, id: &MeetingId) -> Result<Option<(PathBuf, Result<Meeting>)>> {
    Ok(meeting_record_folders(lib, id)?.into_iter().next())
}

/// All canonical record candidates, including unreadable records.
pub fn meeting_record_folders(
    lib: &Library,
    id: &MeetingId,
) -> Result<Vec<(PathBuf, Result<Meeting>)>> {
    meeting_folders(lib, id, &mut Vec::new())
}

fn meeting_folders(
    lib: &Library,
    id: &MeetingId,
    unpublished: &mut Vec<PathBuf>,
) -> Result<Vec<(PathBuf, Result<Meeting>)>> {
    let mut skipped = Vec::new();
    let mut found = Vec::new();
    for dir in lib.scan_meeting_folders(&mut skipped)? {
        if meeting_id_of_folder(&dir).as_ref() != Some(id) {
            continue;
        }
        match lib.load_meeting_candidate(&dir) {
            Ok(Some(meeting)) if meeting.id == *id => found.push((dir, Ok(meeting))),
            Ok(Some(_)) => {}
            Ok(None) => unpublished.push(dir),
            Err(e) => found.push((dir, Err(e))),
        }
    }
    if found.is_empty()
        && let Some(error) = skipped.into_iter().next()
    {
        return Err(error);
    }
    Ok(found)
}

/// What the report says of the meeting's own audio.
fn describe_audio(
    lib: &Library,
    meeting: &Meeting,
    dir: &Path,
    removal: &mut Removal,
    report: &mut DeleteReport,
) {
    let Some(rec) = &meeting.recording else {
        return;
    };
    let owned = owned_recording_file(dir, meeting);
    let references = (rec.handling == Handling::Reference)
        .then_some(&rec.path)
        .into_iter()
        .chain(rec.sources.iter().map(|source| &source.path))
        .chain(rec.original_path.iter().filter(|path| {
            rec.handling == Handling::Copy && cleanup::present_or_unknown(&dir.join(path))
        }));
    let mut seen = BTreeSet::new();
    for (path, is_owned) in owned
        .iter()
        .map(|p| (p, true))
        .chain(references.map(|p| (p, false)))
    {
        let absolute = if is_owned {
            path.clone()
        } else {
            dir.join(path)
        };
        let identity = cleanup::path_identity(&absolute);
        if !seen.insert(identity.clone()) {
            continue;
        }
        let matches = |item: &Path| {
            item == absolute || (!is_owned && cleanup::path_identity(item) == identity)
        };
        if let Some(item) = removal.proven().find(|item| matches(item)) {
            let rel = item.strip_prefix(lib.root()).unwrap_or(item);
            report.owned_audio.push(
                rel.components()
                    .map(|component| component.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/"),
            );
            report.moved_original |= is_owned && rec.handling == Handling::Move;
        } else if is_owned
            && removal
                .left()
                .iter()
                .any(|(item, reason)| matches(item) && *reason == cleanup::Left::LegacyAudio)
            && matches!(cleanup::regular_file(&absolute), Ok(true))
        {
            report.legacy_recording_kept = Some(absolute);
        } else if !is_owned && !removal.left().iter().any(|(item, _)| matches(item)) {
            report
                .referenced_originals_kept
                .push(path.display().to_string());
            removal.leave(absolute, cleanup::Left::Original);
        }
    }
}

/// What a legacy marker still names ([`DeletionMarker`]): the staged
/// folder, the playback caches, the job folders it revoked or finished
/// (each as the holder rule decides now) and, when it owned it, the
/// journal and the discard intent that fenced it.
fn list_marker_items(
    lib: &Library,
    probe: &dyn ProcessProbe,
    marker: &DeletionMarker,
    cache_dir: Option<&Path>,
    removal: &mut Removal,
) -> Result<()> {
    for id in marker.revoked.iter().chain(&marker.finished) {
        let path = lib.root().join(crate::paths::QUEUE_DIR).join(id.as_str());
        if cleanup::present_or_unknown(&path) {
            let reason = legacy_item_doubt(probe, &path);
            removal.doubt(path, reason);
        }
    }
    if marker.owns_journal
        && let Some(session) = &marker.session_id
    {
        let dir = session_dir(&marker.journal_root, session)?;
        if cleanup::present_or_unknown(&dir) {
            let reason = legacy_item_doubt(probe, &dir);
            removal.doubt(dir, reason);
        }
        let intent = discard_intent_path(&marker.journal_root, session)?;
        if cleanup::present_or_unknown(&intent) {
            removal.doubt(intent, Doubt::Legacy);
        }
    }
    // Listed for the person to move aside, never removed here.
    if let Some(cache) = marker.cache_dir.as_ref().and(cache_dir) {
        for sha in &marker.recording_sha256 {
            let path = ops::playback_cache_path(cache, sha);
            if cleanup::present_or_unknown(&path) {
                removal.doubt(path, Doubt::Legacy);
            }
        }
    }
    Ok(())
}

/// Keep the marker's obligation across retries, even when the marker has
/// already been moved. Determine which of its paths may still have a writer.
fn legacy_item_doubt(probe: &dyn ProcessProbe, path: &Path) -> Doubt {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return Doubt::Legacy;
    };
    if let Some(root) = path
        .parent()
        .filter(|parent| parent.ends_with(crate::paths::QUEUE_DIR))
        .and_then(Path::parent)
        // inspected: a job ID parsed from the folder name.
        && let Ok(id) = name.parse::<JobId>()
    {
        match Queue::open_existing(root).and_then(|queue| {
            let Some(queue) = queue else { return Ok(false) };
            let job = queue.get(&id)?;
            Ok(queue.holder_may_write(&job, probe, crate::schema::now()))
        }) {
            Ok(false) | Err(Error::NotFound(_)) => {}
            Ok(true) | Err(_) => return Doubt::LegacyJobInUse,
        }
    } else if is_session_id(name)
        && (path
            .parent()
            .is_some_and(|parent| parent.ends_with(JOURNAL_DIR))
            || matches!(cleanup::is_file(&path.join(SESSION_MANIFEST)), Ok(true)))
        && matches!(
            journal_capture(path, name),
            JournalCapture::Recording { .. } | JournalCapture::Unreadable
        )
    {
        return Doubt::LegacyRecordingInUse;
    }
    Doubt::Legacy
}

/// Check move-out advice from previously saved requests against current
/// holders. A held path becomes movable only after a manual retry replans it.
pub fn check_legacy_holders(probe: &dyn ProcessProbe, entry: &mut PendingEntry) {
    let mut changed = false;
    for item in &mut entry.items {
        if item.reason == Doubt::Legacy {
            let reason = legacy_item_doubt(probe, &item.path);
            changed |= reason != item.reason;
            item.reason = reason;
        }
    }
    if changed {
        entry.set_advice_in(None);
    }
}

fn marker_path(root: &Path, id: &MeetingId) -> PathBuf {
    root.join(DELETING_DIR).join(format!("{id}.json"))
}

fn staged_path(root: &Path, id: &MeetingId) -> PathBuf {
    root.join(DELETED_DIR).join(id.as_str())
}

/// Whether a deletion of meeting `id` is not finished: an earlier
/// version's marker, or a pending removal of the meeting. Its ID is not
/// handed out again until it is ([`Library::new_meeting_id`]), since Try
/// again would act on a new meeting given it. Something that cannot be
/// looked at counts as pending.
pub fn meeting_deleted(lib: &Library, id: &MeetingId) -> bool {
    deletion_pending(lib, id).unwrap_or(true)
}

/// [`meeting_deleted`], with a failure to look as an error.
pub fn deletion_pending(lib: &Library, id: &MeetingId) -> Result<bool> {
    Ok(
        (!legacy_deletion_dismissed(lib.root(), id)? && legacy_deletion_pending(lib.root(), id)?)
            || cleanup::pending_entry(lib.root(), &Target::Meeting(id.clone()))?.is_some(),
    )
}

fn admitted_manual_actions(entry: &PendingEntry) -> Option<&AdmittedManualActions> {
    if !entry.is_meeting_preview() && matches!(entry.target, Target::Meeting(_)) {
        entry.identity.manual_actions.as_ref()
    } else {
        None
    }
}

/// Even an action already detached by a partial commit stays fenced until its retry settles.
pub fn manual_action_deletion_pending(lib: &Library, action_id: &str) -> Result<bool> {
    Ok(cleanup::pending_entries(lib.root())?
        .iter()
        .filter_map(admitted_manual_actions)
        .any(|plan| plan.targets.contains_key(action_id)))
}

fn legacy_deletion_dismissed(root: &Path, id: &MeetingId) -> Result<bool> {
    Ok(cleanup::dismissed_at(root, &Target::Meeting(id.clone()), None)?.is_some())
}

pub(crate) fn legacy_deletion_pending(root: &Path, id: &MeetingId) -> Result<bool> {
    Ok(cleanup::present(&marker_path(root, id))? || cleanup::present(&staged_path(root, id))?)
}

fn read_marker(root: &Path, id: &MeetingId) -> Result<Option<DeletionMarker>> {
    let path = marker_path(root, id);
    if cleanup::present(&path)? && !cleanup::regular_file(&path)? {
        return Err(Error::Schema(
            "deletion marker is not a regular file".into(),
        ));
    }
    match fsutil::read_json::<DeletionMarker>(&path) {
        Ok(marker) if marker.meeting_id == *id => Ok(Some(marker)),
        Ok(_) => Err(Error::Schema(
            "deletion marker names a different meeting".into(),
        )),
        Err(Error::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// What deleting `id` would remove, without changing anything (no lock):
/// the plan [`delete_meeting`] carries out. Its `pending` lists what would
/// keep it pending.
pub fn delete_plan(
    lib: &Library,
    probe: &dyn ProcessProbe,
    opts: &DeleteOptions,
    id: &MeetingId,
) -> Result<DeleteReport> {
    if let Some(entry) = cleanup::pending_entry(lib.root(), &Target::Meeting(id.clone()))?
        && entry.can_dismiss_foreign(lib)
    {
        let mut report = DeleteReport::preview(id);
        report.deletion_started = !entry.untouched;
        report.state = DeleteState::CleanupPending;
        report.pending = Some(entry);
        return Ok(report);
    }
    check_recording_removal(lib, id)?;
    let (removal, mut report) = plan_deletion(lib, probe, opts, id)?;
    if removal.is_proven() {
        report.preview_confirmation = Some(report.confirmation(&removal)?);
    } else if let Some(entry) = &report.pending {
        report.state = DeleteState::CleanupPending;
        report.cleanup_failures = vec![entry.summary()];
    }
    Ok(report)
}

/// Saves a damaged-ledger refusal or reconciles an earlier saved preview, with
/// a caller-supplied admission check evaluated under the writer lock before
/// reconciling any saved refusal record.
pub fn remember_delete_refusal_checked(
    lib: &Library,
    probe: &dyn ProcessProbe,
    opts: &DeleteOptions,
    id: &MeetingId,
    check: impl FnOnce() -> Result<()>,
) -> Result<DeleteReport> {
    let preview = delete_plan(lib, probe, opts, id)?;
    let target = Target::Meeting(id.clone());
    let saved_refusal = cleanup::pending_entry(lib.root(), &target)?
        .is_some_and(|entry| is_owned_delete_preview(lib, &entry));
    if preview
        .pending
        .as_ref()
        .and_then(|entry| entry.ledger_repair_meeting_in(lib.root()))
        .is_none()
        && !saved_refusal
    {
        return Ok(preview);
    }
    recheck_delete_preview(lib, probe, opts, id, check)
}

fn is_owned_delete_preview(lib: &Library, entry: &cleanup::PendingEntry) -> bool {
    entry.is_meeting_preview() && entry.check_profile(lib).is_ok()
}

/// Rechecks a preview and reconciles its saved refusal under the writer lock.
/// `check` admits a retry only while it still refers to the displayed request.
pub fn recheck_delete_preview(
    lib: &Library,
    probe: &dyn ProcessProbe,
    opts: &DeleteOptions,
    id: &MeetingId,
    check: impl FnOnce() -> Result<()>,
) -> Result<DeleteReport> {
    lib.write_for_meeting_cleanup(id, check, |tx| {
        cleanup::fenced(tx.root(), || {
            let lib = tx.library();
            let mut report = delete_plan(lib, probe, opts, id)?;
            let target = Target::Meeting(id.clone());
            let current = cleanup::pending_entry(tx.root(), &target)?;
            if report.preview_confirmation.is_some()
                && !report.deletion_started
                && current
                    .as_ref()
                    .is_some_and(|entry| is_owned_delete_preview(lib, entry))
                && lib.meeting_exists(id)?
            {
                cleanup::clear_pending(tx, &[target])?;
            } else if let Some(entry) = &mut report.pending
                && entry.check_profile(lib).is_ok()
                && !entry.can_dismiss_foreign(lib)
                && entry.untouched
                && current.as_ref().map_or_else(
                    || entry.ledger_repair_meeting_in(tx.root()).is_some(),
                    |current| is_owned_delete_preview(lib, current),
                )
            {
                entry.preview_only = true;
                *entry = cleanup::put_pending(tx, entry)?;
            }
            Ok(report)
        })
    })
}

/// Permanently deletes meeting `id`: its folder (transcript, generated
/// outputs, owned audio), playback caches, job folders and saved capture
/// journal, then its index rows and unreferenced text vectors and the voice
/// samples learned from it (requesting the identity recheck first). Person
/// profiles, other samples, referenced originals and exports stay. One
/// removal ([`cleanup::remove`]): with anything not proven, nothing changes
/// and it is `cleanup_pending`; Try again runs it again.
pub fn delete_meeting(
    lib: &Library,
    probe: &dyn ProcessProbe,
    opts: &DeleteOptions,
    id: &MeetingId,
) -> Result<DeleteReport> {
    delete_meeting_checked(lib, probe, opts, id, || Ok(()))
}

/// A pending deletion with a request check under the library writer lock.
pub fn delete_meeting_checked(
    lib: &Library,
    probe: &dyn ProcessProbe,
    opts: &DeleteOptions,
    id: &MeetingId,
    check: impl FnOnce() -> Result<()>,
) -> Result<DeleteReport> {
    delete_meeting_with_actions(
        lib,
        probe,
        opts,
        id,
        None,
        DeleteActionChoice::default(),
        check,
    )
}

type LearnedSamples = Vec<(PersonId, BTreeSet<String>)>;

fn learned_from(sample: &schema::Voiceprint, id: &MeetingId) -> bool {
    sample.source.kind != VoiceprintKind::Enrollment
        && sample.source.meeting_id.as_ref() == Some(id)
}

/// Voice samples learned from meeting `id` (enrollments excluded), per
/// person, and the embedding models they use; a failure names its file.
fn meeting_samples(
    lib: &Library,
    id: &MeetingId,
) -> std::result::Result<(LearnedSamples, BTreeSet<String>), (PathBuf, Error)> {
    let mut samples = Vec::new();
    let mut models = BTreeSet::new();
    for person in person_ids(lib).map_err(|e| (lib.people_dir(), e))? {
        let file = lib.person_dir(&person).join(crate::paths::VOICEPRINTS_JSON);
        let prints = match lib.load_voiceprints(&person) {
            Ok(prints) => prints,
            Err(e) => return Err((file, e)),
        };
        let ids: BTreeSet<String> = prints
            .embeddings
            .iter()
            .filter(|e| learned_from(e, id))
            .map(|e| {
                models.insert(e.model.clone());
                e.id.clone()
            })
            .collect();
        if !ids.is_empty() {
            crate::ops::validate_voiceprints_owner(&person, &prints).map_err(|e| (file, e))?;
            samples.push((person, ids));
        }
    }
    Ok((samples, models))
}

fn remove_samples(
    tx: &mut WriteTx<'_>,
    id: &MeetingId,
    samples: &[(PersonId, BTreeSet<String>)],
) -> Result<()> {
    for (person, ids) in samples {
        let mut prints = tx.library().load_own_voiceprints(person)?;
        let before = prints.embeddings.len();
        prints
            .embeddings
            .retain(|e| !learned_from(e, id) || !ids.contains(&e.id));
        if prints.embeddings.len() != before {
            tx.save_voiceprints(&prints)?;
        }
    }
    Ok(())
}

/// Plan the complete voiceprint edits while the provisional meetings and
/// reservations can still prove which samples belong to the discard.
fn plan_discard_samples(
    lib: &Library,
    ids: &BTreeSet<MeetingId>,
    removal: &mut Removal,
) -> (Vec<Voiceprints>, BTreeSet<String>) {
    let mut updates = Vec::new();
    let mut models = BTreeSet::new();
    if ids.is_empty() {
        return (updates, models);
    }
    let people = match person_ids(lib) {
        Ok(people) => people,
        Err(e) => {
            removal.failed(&e, &lib.people_dir());
            return (updates, models);
        }
    };
    for person in people {
        let mut prints = match lib.load_voiceprints(&person) {
            Ok(prints) => prints,
            Err(e) => {
                removal.failed(
                    &e,
                    &lib.person_dir(&person).join(crate::paths::VOICEPRINTS_JSON),
                );
                continue;
            }
        };
        let before = prints.embeddings.len();
        prints.embeddings.retain(|sample| {
            if sample.source.kind != VoiceprintKind::Enrollment
                && sample
                    .source
                    .meeting_id
                    .as_ref()
                    .is_some_and(|id| ids.contains(id))
            {
                models.insert(sample.model.clone());
                return false;
            }
            true
        });
        if prints.embeddings.len() != before {
            if let Err(e) = crate::ops::validate_voiceprints_owner(&person, &prints) {
                removal.failed(
                    &e,
                    &lib.person_dir(&person).join(crate::paths::VOICEPRINTS_JSON),
                );
                continue;
            }
            updates.push(prints);
        }
    }
    (updates, models)
}

impl DeleteReport {
    fn preview(id: &MeetingId) -> Self {
        Self {
            meeting_id: id.clone(),
            manual_actions: 0,
            manual_actions_to_delete: 0,
            manual_actions_to_keep: 0,
            manual_actions_changed: false,
            manual_actions_disposition: MeetingDeleteActions::Ask,
            manual_actions_admitted: false,
            action_targets: BTreeMap::new(),
            dry_run: true,
            state: DeleteState::Planned,
            files_removed: 0,
            deletion_started: false,
            owned_audio: Vec::new(),
            legacy_recording_kept: None,
            referenced_originals_kept: Vec::new(),
            moved_original: false,
            voice_samples: 0,
            people_affected: 0,
            playback_caches: 0,
            jobs_cancelled: 0,
            cleanup_failures: Vec::new(),
            left_in_place: Vec::new(),
            pending: None,
            preview_confirmation: None,
        }
    }

    fn confirmation(&self, removal: &Removal) -> Result<String> {
        crate::confirmation::digest(&(removal.digest()?, self, &self.action_targets))
    }

    fn disposition(&mut self, choice: MeetingDeleteActions) {
        self.manual_actions_disposition = choice;
        (self.manual_actions_to_delete, self.manual_actions_to_keep) = match choice {
            MeetingDeleteActions::Ask => (0, 0),
            MeetingDeleteActions::Delete => (self.manual_actions, 0),
            MeetingDeleteActions::Keep => (0, self.manual_actions),
        };
    }

    /// Bind the saved default to the preview, leaving the in-dialog choice open.
    pub fn apply_action_preference(&mut self, preference: MeetingDeleteActions) -> Result<()> {
        if self.manual_actions > 0
            && !self.manual_actions_admitted
            && !self.manual_actions_changed
            && !self.deletion_started
            && preference != MeetingDeleteActions::Ask
        {
            self.disposition(preference);
            if let Some(token) = &mut self.preview_confirmation {
                *token = crate::confirmation::digest(&(&*token, preference))?;
            }
        }
        Ok(())
    }

    fn admit_actions(
        &mut self,
        previous: Option<&PendingEntry>,
        choice: Option<MeetingDeleteActions>,
        confirmed_preview: bool,
    ) -> Result<Option<AdmittedManualActions>> {
        if self.manual_actions_changed {
            // An automatic retry, even with a saved preference, cannot extend consent.
            if !confirmed_preview {
                return Err(crate::confirmation::changed());
            }
        } else if let Some(admitted) = previous.and_then(admitted_manual_actions) {
            if choice.is_some_and(|choice| choice != admitted.disposition) {
                let message = if self.deletion_started {
                    "This deletion has started. Retry without changing the saved manual action choice."
                } else {
                    "This request already has a different manual action choice. Dismiss the pending request and preview the deletion again to change it."
                };
                return Err(Error::Service {
                    code: "manual_action_choice_conflict",
                    message: message.into(),
                });
            }
            return Ok(Some(admitted.clone()));
        }
        if self.manual_actions == 0 && !self.manual_actions_changed {
            return Ok(None);
        }
        if self.deletion_started && choice == Some(MeetingDeleteActions::Delete) {
            return Err(Error::Service {
                code: "manual_action_choice_conflict",
                message: "Deletion already started without a choice for manual actions. Retry with Keep to preserve them.".into(),
            });
        }
        let disposition = if self.deletion_started || self.manual_actions == 0 {
            MeetingDeleteActions::Keep
        } else {
            choice.unwrap_or(self.manual_actions_disposition)
        };
        if disposition == MeetingDeleteActions::Ask {
            return Err(Error::InvalidInput(
                "Choose --manual-actions keep to unlink the manual actions or --manual-actions delete to delete them.".into(),
            ));
        }
        self.disposition(disposition);
        self.manual_actions_admitted = true;
        Ok(Some(AdmittedManualActions {
            disposition,
            targets: std::mem::take(&mut self.action_targets),
        }))
    }

    fn describe_removal(&mut self, lib: &Library, removal: &Removal) {
        self.deletion_started = removal.started();
        if self.deletion_started && self.manual_actions > 0 && !self.manual_actions_admitted {
            self.disposition(MeetingDeleteActions::Keep);
        }
        self.left_in_place = removal.left_items();
        self.pending = removal.pending().map(|mut entry| {
            entry.profile = lib.cleanup_profile().map(Path::to_owned);
            entry
        });
    }

    /// The report of a carried-out deletion: `deleted` exactly when the
    /// removal finished, else `cleanup_pending` with what is left.
    fn settle(&mut self, removed: Removed) {
        self.dry_run = false;
        match removed {
            Removed::Deleted { files } => {
                self.files_removed = files;
                self.state = DeleteState::Deleted;
                self.deletion_started = false;
                self.cleanup_failures.clear();
                self.pending = None;
            }
            Removed::Pending { entry, files } => {
                self.files_removed = files;
                self.state = DeleteState::CleanupPending;
                self.deletion_started = !entry.untouched;
                self.manual_actions_admitted = admitted_manual_actions(&entry).is_some();
                if entry.untouched && !self.manual_actions_admitted {
                    self.disposition(MeetingDeleteActions::Ask);
                }
                self.cleanup_failures = vec![entry.summary()];
                self.pending = Some(entry);
            }
        }
    }
}

/// How old an atomic-write temporary of a dead writer must be before it
/// counts as orphaned and maintenance removes it (a write on a shared
/// folder may be another machine's, in flight).
const ORPHAN_TEMP_MIN_AGE: Duration = Duration::from_secs(10 * 60);

/// Trusted roots and strictly contained non-symlink folders written atomically
/// besides [`Library::temp_dirs`] and [`Queue::temp_dirs`]: the deletion
/// markers, the discard intents and journal ledger for this library, recording
/// journal session folders currently proven by a supported regular
/// `session.json` manifest ([`library_journal_start`]) to belong to `root`
/// (`<data_dir>/journal/<session_id>`, never falling back to stale ledger
/// entries and never scanning foreign or unproven journals sharing `data_dir`),
/// and the user's templates (`<data_dir>/templates`).
fn lifecycle_temp_roots(root: &Path, data_dir: &Path) -> Result<Vec<(PathBuf, Vec<PathBuf>)>> {
    let journal = journal_root(data_dir);
    let mut data_dirs = Vec::new();
    // Validate `journal` (including `.profiles/<id>` for isolated profiles)
    // anchored to `data_dir` before enumerating it so a symlink at
    // `<data_dir>/journal` or an intermediate profile component can never
    // cross into another profile.
    let journal_contained = cleanup::StoreRoot::open(data_dir)?
        .is_some_and(|store| matches!(store.recheck(&journal, fs::Metadata::is_dir), Ok(Some(_))));
    if journal_contained {
        data_dirs.push(journal.join(DISCARD_DIR));
        data_dirs.push(
            journal
                .join(ledger::JOURNAL_DIR)
                .join(ledger::library_key(root)),
        );
        let mut sessions = Vec::new();
        for entry in cleanup::entries(&journal)? {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !is_session_id(name) {
                continue;
            }
            let kind = entry
                .file_type()
                .map_err(|e| Error::io_at(&entry.path(), e))?;
            // inspected: the entry's own type, already read
            if !kind.is_dir() {
                continue;
            }
            let path = entry.path();
            match library_journal_start(root, &path, name) {
                Ok(Some(_started_at)) => sessions.push(path),
                Ok(None) => {
                    // Proven to belong to another library (or gone since listing): skip.
                }
                Err(error) => {
                    // Missing, damaged, mismatched, non-regular, or unsupported-version manifest:
                    // keep unproven session untouched and continue scanning other directories.
                    tracing::debug!(
                        session = name,
                        code = error.code(),
                        "skipping unproven journal folder during orphan temp scan"
                    );
                }
            }
        }
        sessions.sort();
        data_dirs.extend(sessions);
    }
    data_dirs.push(crate::templates::dir(data_dir));
    let mut groups = Vec::new();
    let root_dirs = cleanup::StoreRoot::contained_dirs(root, vec![root.join(DELETING_DIR)])?;
    if !root_dirs.is_empty() {
        groups.push((root.to_path_buf(), root_dirs));
    }
    let contained_data = cleanup::StoreRoot::contained_dirs(data_dir, data_dirs)?;
    if !contained_data.is_empty() {
        groups.push((data_dir.to_path_buf(), contained_data));
    }
    Ok(groups)
}

/// Removes the atomic-write temporaries ([`fsutil::orphan_temps`]: a writer
/// no longer alive, at least ten minutes old) everywhere the library and
/// `data_dir` are written atomically: [`Library::temp_dirs`] and the
/// lifecycle's own folders (the deletion markers, the discard intents,
/// journal ledgers and proven session folders under `data_dir`'s journal, and
/// `data_dir`'s templates) under the library lock, and [`Queue::temp_dirs`]
/// under the queue lock too, never crossing symlinks. Writes in flight (a live
/// writer, this process, a recent file) and every other file stay. Returns how
/// many were removed. For the agent's periodic maintenance and `library repair`.
pub fn sweep_orphan_temps(
    lib: &Library,
    data_dir: &Path,
    probe: &dyn ProcessProbe,
) -> Result<usize> {
    lib.write(|tx| {
        let mut removed = tx.sweep_orphan_temps(probe, ORPHAN_TEMP_MIN_AGE)?;
        for (trusted_root, dirs) in lifecycle_temp_roots(tx.root(), data_dir)? {
            let Some(store) = cleanup::StoreRoot::open(&trusted_root)? else {
                continue;
            };
            for dir in dirs {
                removed += store.sweep_orphan_temps_in(&dir, false, probe, ORPHAN_TEMP_MIN_AGE)?;
            }
        }
        if let Some(queue) = Queue::open_existing(tx.root())? {
            removed += queue.sweep_orphan_temps(tx, probe, ORPHAN_TEMP_MIN_AGE)?;
        }
        Ok(removed)
    })
}

/// One orphan matched by a repair preview. The path alone would also match
/// a replacement file.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OrphanTemp {
    path: PathBuf,
    modified: std::time::SystemTime,
    len: u64,
    #[serde(skip)]
    identity: Option<cleanup::FileIdentity>,
}

/// Private confirmation representation of an [`OrphanTemp`], binding the
/// file's OS identity into preview digests without exposing it in public JSON.
#[derive(Clone, Debug, Serialize)]
pub struct OrphanTempConfirmation<'a> {
    path: &'a Path,
    modified: std::time::SystemTime,
    len: u64,
    identity: Option<cleanup::FileIdentity>,
}

impl OrphanTemp {
    /// Returns the identity-bound representation used only for confirmation
    /// preview digests (`--expect-preview`).
    pub fn confirmation_record(&self) -> OrphanTempConfirmation<'_> {
        OrphanTempConfirmation {
            path: &self.path,
            modified: self.modified,
            len: self.len,
            identity: self.identity,
        }
    }
}

fn orphan_temp_targets_in(
    store: &cleanup::StoreRoot,
    dir: &Path,
    allow_root: bool,
    probe: &dyn ProcessProbe,
) -> Result<Vec<OrphanTemp>> {
    let Some(checked_dir) = (match store.recheck_dir(dir, allow_root) {
        Ok(found) => found,
        Err(_) => return Ok(Vec::new()),
    }) else {
        return Ok(Vec::new());
    };
    let mut targets = Vec::new();
    for path in fsutil::orphan_temps(&checked_dir, probe, ORPHAN_TEMP_MIN_AGE)? {
        let Some(name) = path.file_name() else {
            continue;
        };
        let candidate = dir.join(name);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => meta, // inspected: metadata already read
            Ok(_) => continue,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(Error::io_at(&path, error)),
        };
        let identity = match store.regular_file_info(&candidate) {
            Ok(Some((id, _))) => Some(id),
            Ok(None) | Err(_) => continue,
        };
        // inspected: no time, never judged old enough to remove
        if let Ok(modified) = meta.modified() {
            targets.push(OrphanTemp {
                path: candidate,
                modified,
                len: meta.len(),
                identity,
            });
        }
    }
    Ok(targets)
}

/// Remove still-matching orphan temps from the admitted preview after
/// revalidating under the library and queue locks that each directory still
/// belongs to this library without crossing symlinks and each file keeps its
/// previewed identity, timestamp and length.
pub fn sweep_admitted_orphan_temps(
    lib: &Library,
    data_dir: &Path,
    probe: &dyn ProcessProbe,
    targets: &[OrphanTemp],
) -> Result<usize> {
    if targets.is_empty() {
        return Ok(0);
    }
    lib.write(|tx| {
        let queue = Queue::open_existing(tx.root())?;
        let _queue_guard = queue
            .as_ref()
            .map(Queue::lock_for_maintenance)
            .transpose()?;
        let mut allowed = HashMap::<PathBuf, (PathBuf, bool)>::new();
        for dir in tx.library().temp_dirs()? {
            let allow_root = dir == tx.root();
            allowed.insert(dir, (tx.root().to_path_buf(), allow_root));
        }
        if let Some(queue) = &queue {
            for dir in queue.temp_dirs()? {
                allowed.insert(dir, (tx.root().to_path_buf(), false));
            }
        }
        for (trusted_root, dirs) in lifecycle_temp_roots(tx.root(), data_dir)? {
            for dir in dirs {
                allowed.insert(dir, (trusted_root.clone(), false));
            }
        }
        let mut dirs = BTreeMap::<_, Vec<_>>::new();
        for target in targets {
            if let Some(dir) = target.path.parent() {
                dirs.entry(dir.to_path_buf()).or_default().push(target);
            }
        }
        let mut removed = 0;
        for (dir, approved) in dirs {
            let Some((trusted_root, allow_root)) = allowed.get(&dir) else {
                continue;
            };
            let Some(store) = cleanup::StoreRoot::open(trusted_root)? else {
                continue;
            };
            for current in orphan_temp_targets_in(&store, &dir, *allow_root, probe)? {
                if approved.contains(&&current)
                    && matches!(store.recheck_dir(&dir, *allow_root), Ok(Some(_)))
                    && store.remove_pinned_orphan_temp(&current.path, current.identity)?
                {
                    removed += 1;
                }
            }
        }
        Ok(removed)
    })
}

/// Meeting targets already named by the legacy deletion files and folders.
fn legacy_removal_targets(root: &Path) -> Result<BTreeSet<MeetingId>> {
    let dir = root.join(DELETING_DIR);
    let mut ids = BTreeSet::new();
    for (folder, suffix) in [(&dir, ".json"), (&root.join(DELETED_DIR), "")] {
        ids.extend(file_names(folder)?.iter().filter_map(|name| {
            name.strip_suffix(suffix)
                // inspected: skip names that are not meeting IDs.
                .and_then(|n| MeetingId::parse(n).ok())
        }));
    }
    if !ids.is_empty() {
        let dismissed = cleanup::dismissed_legacy_meetings(root)?;
        ids.retain(|id| !dismissed.contains(id));
    }
    Ok(ids)
}

/// Preserve earlier discard decisions and make old markers visible as requests.
pub fn register_legacy_removals(
    lib: &Library,
    probe: &dyn ProcessProbe,
    opts: &DeleteOptions,
) -> Result<()> {
    cleanup::preserve_discard_history(lib)?;
    let ids = legacy_removal_targets(lib.root())?;
    if ids.is_empty() {
        return Ok(());
    }
    lib.write(|tx| {
        cleanup::fenced(lib.root(), || {
            for id in ids {
                if legacy_deletion_dismissed(lib.root(), &id)? {
                    continue;
                }
                let previous = cleanup::pending_entry(lib.root(), &Target::Meeting(id.clone()))?;
                let marker = marker_path(lib.root(), &id);
                let marker_identity = fsutil::stable_path(&marker);
                if previous.as_ref().is_none_or(|entry| {
                    entry.check_profile(tx.library()).is_ok()
                        && entry.items.iter().any(|i| {
                            i.reason == Doubt::RestoreRemovalRecord
                                || i.reason == Doubt::Legacy
                                    && (i.path == marker
                                        || fsutil::stable_path(&i.path) == marker_identity)
                        })
                }) && let Some(mut pending) = plan_deletion(lib, probe, opts, &id)?.1.pending
                {
                    // The marker is evidence of an earlier committed deletion.
                    pending.untouched = false;
                    cleanup::put_pending(tx, &pending)?;
                }
            }
            Ok(())
        })
    })
}

fn check_recording_removal(lib: &Library, id: &MeetingId) -> Result<()> {
    if let Some(recording) = cleanup::pending_entry(lib.root(), &Target::Recording(id.clone()))? {
        recording.check_profile(lib)?;
    }
    Ok(())
}

/// Confirm a meeting deletion with the previewed default and any explicit choice.
pub fn delete_meeting_with_actions(
    lib: &Library,
    probe: &dyn ProcessProbe,
    opts: &DeleteOptions,
    id: &MeetingId,
    expected: Option<&str>,
    actions: DeleteActionChoice,
    check: impl FnOnce() -> Result<()>,
) -> Result<DeleteReport> {
    lib.write_for_meeting_cleanup(id, check, |tx| {
        let mut index = Index::open(tx.root())?;
        let root = tx.root().to_owned();
        cleanup::fenced(&root, || {
            check_recording_removal(tx.library(), id)?;
            let previous = cleanup::pending_entry(tx.root(), &Target::Meeting(id.clone()))?;
            if let Some(entry) = &previous {
                entry.check_profile(tx.library())?;
            }
            let planned = cleanup::decide(|| plan_deletion(tx.library(), probe, opts, id))?;
            let (removal, report) = planned.unzip(|plan| plan);
            let mut report = report.into_plan();
            if expected.is_some() && removal.get().is_proven() {
                report.preview_confirmation = Some(report.confirmation(removal.get())?);
            }
            report.apply_action_preference(actions.preference)?;
            if expected.is_some() && report.preview_confirmation.take().as_deref() != expected {
                return Err(crate::confirmation::changed());
            }
            let admitted =
                report.admit_actions(previous.as_ref(), actions.choice, expected.is_some())?;
            let removal = removal.map(|mut removal| {
                removal.manual_actions.clone_from(&admitted);
                removal
            });
            let removed = cleanup::remove(tx, removal, |tx| {
                record_retained_audio(tx.root(), &report)?;
                if let Some(admitted) = &admitted {
                    admitted.apply(tx, &mut index, id)?;
                }
                record_meeting_gone(tx, &mut index, id)
            })?;
            report.settle(removed);
            if report.state == DeleteState::Deleted {
                tx.finish_deleted_merge(id)?;
            }
            Ok(report)
        })
    })
}

fn linked_action_targets(
    lib: &Library,
    id: &MeetingId,
    actions: &[crate::manual_actions::ManualAction],
) -> Result<BTreeMap<String, String>> {
    actions
        .iter()
        .filter(|action| action.meeting_id.as_ref() == Some(id))
        .map(|action| {
            // A merge can change the displayed owner without changing actions.json.
            // Conversely, two stored IDs can resolve to the same person or to none.
            let owner = action.resolved(lib)?.owner_person_id;
            let revision = crate::confirmation::digest(&(action, owner))?;
            Ok((action.id.clone(), revision))
        })
        .collect()
}

impl AdmittedManualActions {
    fn deletes(&self, id: &str, revision: &str) -> bool {
        self.disposition == MeetingDeleteActions::Delete
            && self
                .targets
                .get(id)
                .is_some_and(|approved| approved == revision)
    }

    fn apply(&self, tx: &WriteTx<'_>, index: &mut Index, id: &MeetingId) -> Result<()> {
        let mut actions = crate::manual_actions::load(tx.library())?;
        let current = linked_action_targets(tx.library(), id, &actions)?;
        actions.retain_mut(|action| {
            if action.meeting_id.as_ref() != Some(id) {
                return true;
            }
            // After unlinking starts, finish the deletion but preserve any changed actions.
            if current
                .get(&action.id)
                .is_some_and(|revision| self.deletes(&action.id, revision))
            {
                return false;
            }
            action.link(None);
            action.touch();
            true
        });
        if !current.is_empty() {
            crate::manual_actions::save(tx, &actions)?;
        }
        // A previous attempt could have saved the file before its index update failed.
        crate::manual_actions::after_owner_change(tx, index);
        Ok(())
    }
}

// ---- discard ----

/// What [`discard_session`] did.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DiscardReport {
    pub session_id: String,
    /// Provisional meetings of the session deleted.
    pub meetings_deleted: usize,
    /// Job folders of the session removed.
    pub jobs_cancelled: usize,
    /// Folders an unpublished attempt left (and the samples learned under
    /// their meeting ID) removed.
    pub unpublished_removed: usize,
    /// Cleanup finished and the intent was removed.
    pub complete: bool,
    /// Set when the session had been saved before the discard: it stays.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_meeting: Option<MeetingId>,
    pub failures: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left_in_place: Vec<cleanup::LeftItem>,
    /// What keeps the discard pending, with the one instruction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<DiscardPreview>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DiscardPreview {
    pub token: String,
    pub files: Vec<PathBuf>,
}

#[derive(Clone, Copy)]
pub enum DiscardConsent<'a> {
    Original,
    Review,
    Confirm(&'a str),
}

/// Who may still be capturing into a session's journal, as the caller knows
/// it; [`discard_session`] erases a journal only when no capture can still
/// write it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureOwnership {
    /// No capture of this data folder runs in any process: the agent's
    /// startup, under its single-instance lock and before it admits a
    /// capture. A journal still marked `recording` is a crash's orphan
    /// whatever PID it names (PIDs are reused).
    NoneRunning,
    /// The running agent; `live` when it still captures this session or is
    /// still stopping it.
    Agent { live: bool },
}

/// A session journal's capture state, read from its manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JournalCapture {
    /// No manifest (never written, or already removed).
    Missing,
    /// Capture closed the journal.
    Stopped,
    /// Marked `recording` by process `owner_pid`.
    Recording { owner_pid: u32 },
    /// The manifest does not read as this session's: never treated as
    /// permission to erase.
    Unreadable,
}

/// The few manifest fields lifecycle decisions need (the capture crate owns
/// the full format).
#[derive(Deserialize)]
struct ManifestOwner {
    #[serde(rename = "version")]
    _version: JournalVersion,
    session_id: String,
    state: String,
    owner_pid: u32,
}

/// When the journal's session started (UTC), as the record job names the
/// meeting folder it creates.
#[derive(Deserialize)]
struct ManifestStart {
    #[serde(rename = "version")]
    _version: JournalVersion,
    session_id: String,
    started_at: DateTime<chrono::Utc>,
    #[serde(default)]
    meta: ManifestLibrary,
}

#[derive(Default, Deserialize)]
struct ManifestLibrary {
    library_root: Option<PathBuf>,
}

/// File in a record job's folder naming the meeting it publishes; the
/// pipeline's record job writes it before anything moves into the library.
pub const RECORD_MEETING_ID_FILE: &str = cleanup::JobArtifact::MEETING_ID_FILE;

/// Meeting folders `YYYY/MM/<name>` that hold no `meeting.json`, each with
/// the meeting ID its name ends in (`-<6 hex>`) when it does; sorted.
fn folders_without_meeting(root: &Path) -> Result<Vec<(PathBuf, Option<MeetingId>)>> {
    let subdirs = |dir: &Path| -> Result<Vec<PathBuf>> {
        let mut subdirs = Vec::new();
        for entry in cleanup::entries(dir)? {
            let file_type = entry
                .file_type()
                .map_err(|e| Error::io_at(&entry.path(), e))?;
            // inspected: the entry's own type, already read
            if file_type.is_dir() {
                subdirs.push(entry.path());
            }
        }
        Ok(subdirs)
    };
    let mut out = Vec::new();
    for year in subdirs(root)?.into_iter().filter(|p| is_digits(p, 4)) {
        for month in subdirs(&year)?.into_iter().filter(|p| is_digits(p, 2)) {
            for dir in subdirs(&month)? {
                if cleanup::present(&dir.join(crate::paths::MEETING_JSON))? {
                    continue;
                }
                out.push((dir.clone(), meeting_id_of_folder(&dir)));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// The meeting ID a meeting folder's name ends in (`-<6 hex>`), if any.
pub fn meeting_id_of_folder(dir: &Path) -> Option<MeetingId> {
    dir.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.rsplit_once('-'))
        // inspected: a folder name, not I/O
        .and_then(|(_, hex)| MeetingId::parse(&format!("m-{hex}")).ok())
}

/// Meeting folders of meeting `id` that hold no `meeting.json` (what a
/// record attempt that failed before publishing left), sorted, their name
/// starting with `started` (the meeting's start, `%Y-%m-%d-%H%M`) when
/// given. Matched by the stable ID suffix, never by the title part of the
/// name, so a title changed between attempts still finds the earlier
/// folder. Read-only; call it under the library lock that also commits what
/// it decides.
pub fn unpublished_meeting_dirs(
    root: &Path,
    id: &MeetingId,
    started: Option<&str>,
) -> Result<Vec<PathBuf>> {
    Ok(folders_without_meeting(root)?
        .into_iter()
        .filter(|(dir, found)| {
            found.as_ref() == Some(id)
                && started.is_none_or(|s| {
                    dir.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(s))
                })
        })
        .map(|(dir, _)| dir)
        .collect())
}

/// Reads the capture state of the journal in `dir` of session `session_id`.
fn journal_capture(dir: &Path, session_id: &str) -> JournalCapture {
    let path = dir.join(SESSION_MANIFEST);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return JournalCapture::Missing,
        Err(_) => return JournalCapture::Unreadable,
    };
    match serde_json::from_slice::<ManifestOwner>(&bytes) {
        Ok(m) if m.session_id == session_id && m.state == "stopped" => JournalCapture::Stopped,
        Ok(m) if m.session_id == session_id && m.state == "recording" => {
            JournalCapture::Recording {
                owner_pid: m.owner_pid,
            }
        }
        _ => JournalCapture::Unreadable,
    }
}

/// Whether a capture may still write the journal: one the agent says it
/// still runs or stops, or a `recording` journal whose owner is another
/// process that is alive. A `recording` journal of this process the agent no
/// longer captures, of a dead process, or found while no capture runs at all
/// is an orphan of a crash or a failed stop.
fn capture_may_be_live(
    state: JournalCapture,
    ownership: CaptureOwnership,
    probe: &dyn ProcessProbe,
) -> bool {
    match (ownership, state) {
        (CaptureOwnership::Agent { live: true }, _) => true,
        (CaptureOwnership::NoneRunning, _) => false,
        (CaptureOwnership::Agent { live: false }, JournalCapture::Recording { owner_pid }) => {
            owner_pid != probe.current_pid() && probe.is_alive(owner_pid)
        }
        (CaptureOwnership::Agent { live: false }, _) => false,
    }
}

/// Cleans up a recording whose discard intent exists, as one removal
/// ([`cleanup::remove`]): its provisional meetings (as a meeting deletion
/// takes them), the session's job folders, what an unpublished attempt
/// left, the live-preview decisions and the journal; then the learned
/// samples and index rows, and the intent last. Nothing is touched while a
/// capture may still write the journal (`ownership`, the manifest's owner
/// and the probe decide). Anything not proven keeps it all, with the
/// intent, as a pending entry for manual retry. A saved meeting of the
/// session ends the discard without removing anything. Name-only people
/// created during the session stay, as everywhere.
pub fn discard_session(
    lib: &Library,
    probe: &dyn ProcessProbe,
    opts: &DeleteOptions,
    session_id: &str,
    ownership: CaptureOwnership,
) -> Result<DiscardReport> {
    discard_session_checked(
        lib,
        probe,
        opts,
        session_id,
        ownership,
        DiscardConsent::Original,
        || Ok(()),
    )
}

/// The same check at preview, confirmation and cleanup. Scheduled retries
/// need the journal even when no worker currently holds the lease.
pub fn journal_finalization_busy(
    lib: &Library,
    probe: &dyn ProcessProbe,
    journal: &Path,
    session: &str,
) -> Result<bool> {
    let Some(queue) = Queue::open_existing(lib.root())? else {
        return Ok(false);
    };
    let id = JobId::for_key(crate::queue::RECORD_FINAL_KIND, session);
    match queue.get(&id) {
        Ok(job) => Ok(queue.holder_now(&job, probe).live()
            || (job.claimable_state()
                && lib.matches_recording_job_journal(&job, session, journal))),
        Err(Error::NotFound(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// A pending discard with a request check under the library writer lock.
pub fn discard_session_checked(
    lib: &Library,
    probe: &dyn ProcessProbe,
    opts: &DeleteOptions,
    session_id: &str,
    ownership: CaptureOwnership,
    consent: DiscardConsent<'_>,
    check: impl FnOnce() -> Result<()>,
) -> Result<DiscardReport> {
    let mut report = DiscardReport {
        session_id: session_id.to_owned(),
        ..DiscardReport::default()
    };
    let target = Target::Session(session_id.to_owned());
    let removed = ops::with_index_checked(lib, check, |tx, index| {
        let previous = cleanup::pending_entry(tx.root(), &target)?
            .map(|entry| entry.for_profile(tx.library()));
        if let Some(entry) = &previous {
            entry.check_profile(tx.library())?;
        }
        let journal_root = &opts.journal_root;
        let journal = session_dir(journal_root, session_id)?;
        let session = Owner::Session(session_id.to_owned());
        let intent = discard_intent_path(journal_root, session_id)?;
        let fence = discard_fence_path(journal_root, session_id)?;
        let discards = journal_root.join(DISCARD_DIR);
        if !discard_requested(tx.root(), journal_root, session_id)? {
            if matches!(consent, DiscardConsent::Confirm(_)) {
                return Err(crate::confirmation::changed());
            }
            return Ok(cleanup::Removed::Deleted { files: 0 });
        }
        let capture = journal_capture(&journal, session_id);
        let root = tx.root().to_owned();
        cleanup::fenced(&root, || {
            let mut review = None;
            let mut journal_only = false;
            let mut partial = None;
            let mut meetings = Vec::new();
            let mut unpublished = Vec::new();
            let mut voiceprints = Vec::new();
            let mut models = BTreeSet::new();
            let planned = cleanup::decide(|| {
                let title = previous
                    .as_ref()
                    .and_then(|entry| entry.title.clone())
                    .or_else(|| display_recording_title(tx.library(), &journal, session_id));
                let mut removal =
                    Removal::new(target.clone(), title, root.join(crate::paths::INDEX_DIR));
                require_local_recording(tx.library(), &session, None, Some(&mut removal))?;
                if capture_may_be_live(capture, ownership, probe) {
                    removal.doubt(&journal, Doubt::RecordingInUse);
                    return Ok(removal);
                }
                let bound = match bound_discard(journal_root, session_id) {
                    Ok(Some(intent)) => intent,
                    // The intent is removed after the journal and the record
                    // update. Finish a leftover fence before clearing the list.
                    Ok(None)
                        if previous.as_ref().is_some_and(|entry| {
                            !entry.untouched
                                && entry.items.iter().any(|item| {
                                    (item.path == intent || item.path == fence)
                                        && matches!(item.reason, Doubt::Waiting | Doubt::NotRemoved)
                                })
                        }) && cleanup::is_dir(&discards)?
                            && !cleanup::present(&journal)? =>
                    {
                        removal.file_in(journal_root, &fence);
                        return Ok(removal);
                    }
                    Ok(None) | Err(_) => {
                        removal.doubt(&intent, Doubt::RestoreRemovalRecord);
                        return Ok(removal);
                    }
                };
                let digest = discard_digest(journal_root, session_id)?;
                let files = previous
                    .as_ref()
                    .filter(|entry| digest.is_some() && entry.discard_digest() == digest)
                    .and_then(|entry| entry.capture_files.as_deref());
                let legacy = bound.needs_confirmation();
                let journal_present = cleanup::present(&journal)?;
                let replaced_capture = journal_present
                    && files.is_none()
                    && matches!(
                        (&bound.capture, discard_capture_mark(&journal)),
                        (Some(expected), Ok(current))
                            if matches!(
                                (capture_identity(expected), capture_identity(&current)),
                                (Some(a), Some(b)) if a != b
                            )
                    );
                let frozen_legacy_journal = journal_present
                    && !replaced_capture
                    && journal_is_frozen_legacy(tx.library(), journal_root, session_id)?;
                if frozen_legacy_journal {
                    removal.leave(&journal, cleanup::Left::LegacyAudio);
                    removal.doubt(&journal, Doubt::LegacyCapture);
                    return Ok(removal);
                }
                review = digest.filter(|_| legacy && files.is_none() && journal_present);
                let retained = if review.is_some() {
                    Doubt::ConfirmDiscard
                } else {
                    Doubt::RetainedCapture
                };
                if review.is_some() && matches!(consent, DiscardConsent::Original) {
                    removal.leave(&journal, cleanup::Left::Unlisted);
                    removal.doubt(&journal, Doubt::ConfirmDiscard);
                    return Ok(removal);
                }
                let accepts_legacy = |mark| {
                    legacy
                        && capture != JournalCapture::Unreadable
                        && capture_identity(mark).is_some_and(|(id, _, origin)| {
                            id == session_id
                                && (bound.journal_only
                                    || origin == Some(cleanup::path_identity(&root)))
                        })
                };
                let mark = if journal_present {
                    match (&bound.capture, discard_capture_mark(&journal)) {
                        (Some(expected), Ok(current)) if *expected == current => {
                            Some(Some(current))
                        }
                        (None, Ok(current)) if accepts_legacy(&current) => Some(Some(current)),
                        (_, _) if files.is_some() && capture == JournalCapture::Missing => {
                            Some(None)
                        }
                        (Some(expected), Ok(current))
                            if files.is_none()
                                && matches!((capture_identity(expected), capture_identity(&current)),
                                (Some(a), Some(b)) if a != b) =>
                        {
                            removal.leave(&journal, cleanup::Left::Changed);
                            None
                        }
                        (expected, _) => {
                            removal.leave(
                                &journal,
                                if expected.is_some() || files.is_some() {
                                    cleanup::Left::Changed
                                } else {
                                    cleanup::Left::Unlisted
                                },
                            );
                            removal.doubt(&journal, retained);
                            return Ok(removal);
                        }
                    }
                } else {
                    None
                };
                let resuming_discard = previous.as_ref().is_some_and(|entry| !entry.untouched);
                if bound.journal_only {
                    journal_only = true;
                    let mut saved_meeting = None;
                    if let Some(proof) = &bound.journal_proof {
                        if proof.session_id != session_id
                            || cleanup::path_identity(&proof.library_root)
                                != cleanup::path_identity(&root)
                            || (journal_present && mark.is_none())
                        {
                            removal.doubt(&journal, retained);
                            return Ok(removal);
                        }
                        if journal_finalization_busy(lib, probe, &journal, session_id)? {
                            removal.doubt(&journal, Doubt::RecordingInUse);
                            return Ok(removal);
                        }
                        let store = ledger::Store::library(&root);
                        let file = store.file(&session);
                        let pointer = match store.read(&session) {
                            Ok(Some(ledger)) if !store.awaiting_repair(&file) => ledger.meeting,
                            Ok(_) | Err(_) => None,
                        };
                        let Some(id) = pointer else {
                            removal.doubt(file, Doubt::RestoreLedger);
                            if journal_present {
                                removal.doubt(&journal, retained);
                            }
                            return Ok(removal);
                        };
                        let meeting = match lib.load_meeting(&id) {
                            Ok(meeting) => meeting,
                            Err(_) if journal_present => {
                                removal.doubt(&journal, retained);
                                return Ok(removal);
                            }
                            Err(error) => return Err(error),
                        };
                        if meeting.id != id
                            || cleanup::recording_session(&meeting) != Some(session_id)
                            || meeting.processing.status != ProcessingStatus::Done
                            || bound
                                .capture
                                .as_ref()
                                .and_then(capture_identity)
                                .is_none_or(|(_, start, _)| start != meeting.started_at)
                        {
                            removal.doubt(&journal, retained);
                            return Ok(removal);
                        }
                        saved_meeting = Some(meeting);
                    }
                    if let Some(mark) = mark {
                        plan_journal_only_discard(
                            &mut removal,
                            lib,
                            journal_root,
                            &journal,
                            &session,
                            mark.is_none(),
                        );
                        if !removal.lists(&journal) {
                            removal.doubt(&journal, retained);
                        }
                        removal.fence_capture(&journal, mark, files);
                    }
                    if journal_present && let Some(proof) = &bound.journal_proof {
                        removal.bind_capture_proof(
                            journal_root,
                            &journal,
                            tx.root(),
                            proof,
                            resuming_discard,
                            saved_meeting.as_ref().map(|m| &m.id),
                        )?;
                    }
                    partial = saved_meeting.filter(|m| !m.processing.missing_audio_gaps.is_empty());
                    removal.file_in(journal_root, &intent);
                    removal.file_in(journal_root, &fence);
                    removal.order_by(|path| u8::from(path == intent || path == fence));
                    return Ok(removal);
                }
                let lib = tx.library();
                let store = ledger::Store::library(lib.root());
                let session_ledger = store.file(&session);
                let restore =
                    previous.iter().flat_map(|entry| &entry.items).any(|item| {
                        item.path == session_ledger && item.reason == Doubt::RestoreLedger
                    }) || store.awaiting_repair(&session_ledger);
                let pointer = match store.read(&session) {
                    Ok(Some(ledger)) if !store.awaiting_repair(&session_ledger) => ledger.meeting,
                    Ok(None) if !restore => None,
                    Ok(_) | Err(_) => {
                        removal.doubt(session_ledger, Doubt::RestoreLedger);
                        return Ok(removal);
                    }
                };
                let stores = stores(lib, opts.cache_dir.as_deref(), Some(journal_root));
                let hold = |dir: &Path, session: &str| match journal_capture(dir, session) {
                    JournalCapture::Unreadable => Some(Doubt::Damaged),
                    state => capture_may_be_live(state, ownership, probe)
                        .then_some(Doubt::RecordingInUse),
                };
                let scope = if matches!(mark, Some(None)) {
                    Scope::DiscardRemainder(journal.as_path())
                } else {
                    Scope::Everything
                };
                let mut taken = Vec::new();
                if let Some(id) = pointer {
                    match meeting_folder(lib, &id) {
                        Ok(Some((_, Ok(meeting))))
                            if meeting.processing.status == ProcessingStatus::Done =>
                        {
                            review = None;
                            report.saved_meeting = Some(meeting.id);
                            removal.file_in(journal_root, &intent);
                            removal.file_in(journal_root, &fence);
                            removal.order_by(|_| 1);
                            return Ok(removal);
                        }
                        Ok(Some((dir, Err(_)))) => {
                            removal.doubt(dir, Doubt::RestoreMeeting);
                            return Ok(removal);
                        }
                        Ok(found) => {
                            require_local_recording(
                                lib,
                                &Owner::Meeting(id.clone()),
                                Some(journal_root),
                                Some(&mut removal),
                            )?;
                            if found.is_some() {
                                meetings.push(id.clone());
                            } else {
                                unpublished.push(id.clone());
                            }
                            taken.push(ledger::plan_owner(
                                &stores,
                                &Owner::Meeting(id),
                                scope,
                                probe,
                                &hold,
                                None,
                                match &found {
                                    Some((dir, Ok(meeting))) => Some((dir.as_path(), meeting)),
                                    _ => None,
                                },
                                &mut removal,
                            ));
                        }
                        Err(e) => {
                            removal.failed(&e, &stores.library.file(&session));
                            return Ok(removal);
                        }
                    }
                }
                taken.push(ledger::plan_owner(
                    &stores,
                    &session,
                    scope,
                    probe,
                    &hold,
                    None,
                    None,
                    &mut removal,
                ));
                if cleanup::present_or_unknown(&journal)
                    && !removal.lists(&journal)
                    && !removal.left().iter().any(|(path, _)| path == &journal)
                {
                    removal.leave(&journal, cleanup::Left::Unlisted);
                }
                if let Some(mark) = mark {
                    if removal.lists(&journal) {
                        removal.fence_capture(&journal, mark, files);
                    } else {
                        removal.doubt(&journal, retained);
                    }
                } else {
                    removal.exclude(&journal);
                }
                if journal_present && let Some(proof) = &bound.journal_proof {
                    removal.bind_capture_proof(
                        journal_root,
                        &journal,
                        tx.root(),
                        proof,
                        resuming_discard,
                        None,
                    )?;
                }
                report.jobs_cancelled = taken.iter().map(|t| t.jobs).sum();
                report.unpublished_removed = unpublished.len();
                let ids = meetings.iter().chain(&unpublished).cloned().collect();
                (voiceprints, models) = plan_discard_samples(lib, &ids, &mut removal);
                if !removal
                    .left()
                    .iter()
                    .any(|(_, reason)| *reason == cleanup::Left::OtherProfile)
                {
                    match crate::live_identity::check_sidecar(lib.root(), session_id) {
                        Ok(crate::live_identity::SidecarCheck::Absent) => {}
                        Ok(crate::live_identity::SidecarCheck::Owned { path, stamp, .. }) => {
                            let matched = match bound.live_sidecar.as_ref() {
                                Some((expected_id, expected_mark))
                                    if stamp.1 == *expected_mark
                                        && taken.iter().any(|t| !t.ledgers.is_empty()) =>
                                {
                                    match cleanup::StoreRoot::open(lib.root()) {
                                        Ok(Some(store)) => store
                                            .identity()
                                            .map(|root_id| {
                                                stamp.0.matches_persisted(*expected_id, root_id)
                                            })
                                            .map_err(|e| Error::io_at(lib.root(), e)),
                                        Ok(None) => Ok(false),
                                        Err(e) => Err(e),
                                    }
                                }
                                _ => Ok(false),
                            };
                            match matched {
                                Ok(true) => {
                                    removal.marked_file_in(lib.root(), &path, &stamp.1);
                                }
                                Ok(false) => removal.leave(path, cleanup::Left::Changed),
                                Err(e) => removal.failed(&e, lib.root()),
                            }
                        }
                        Ok(crate::live_identity::SidecarCheck::Foreign { path, .. }) => {
                            removal.leave(path, cleanup::Left::Changed);
                        }
                        Err(e) => removal.failed(&e, lib.root()),
                    }
                }
                removal.file_in(journal_root, &intent);
                removal.file_in(journal_root, &fence);
                let ledgers: Vec<&PathBuf> = taken.iter().flat_map(|t| &t.ledgers).collect();
                let folders: Vec<&PathBuf> = taken.iter().flat_map(|t| &t.folders).collect();
                removal.order_by(|path| {
                    if path == fence {
                        5
                    } else if path == intent {
                        4
                    } else if ledgers.contains(&&path.to_path_buf()) {
                        3
                    } else if folders.contains(&&path.to_path_buf()) {
                        2
                    } else if path.ends_with(crate::paths::MEETING_JSON) {
                        1
                    } else {
                        0
                    }
                });
                Ok(removal)
            })?;
            if matches!(consent, DiscardConsent::Confirm(_))
                && (review.is_none() || !planned.get().is_proven())
            {
                return Err(crate::confirmation::changed());
            }
            if let Some(digest) = review
                && planned.get().is_proven()
            {
                let token = crate::confirmation::digest(&(planned.get().digest()?, digest))?;
                match consent {
                    DiscardConsent::Review => {
                        report.preview = Some(DiscardPreview {
                            token,
                            files: planned.get().planned_files(),
                        });
                        return Ok(cleanup::Removed::Pending {
                            entry: previous.ok_or_else(crate::confirmation::changed)?,
                            files: 0,
                        });
                    }
                    DiscardConsent::Confirm(expected) if expected == token => {}
                    _ => return Err(crate::confirmation::changed()),
                }
            }
            report.left_in_place = planned.get().left_items();
            report.meetings_deleted = meetings.len();
            let job_id = JobId::for_key(crate::queue::RECORD_FINAL_KIND, session_id);
            let mut clear_receipt = !journal_only && report.saved_meeting.is_none();
            let removed = cleanup::remove(tx, planned, |tx| {
                // Journal gone, intent and fence still durable. A retry can
                // finish the record update even if the previous save tore.
                if journal_only {
                    if let Some(meeting) = partial.as_mut() {
                        meeting.processing.partial_rescue_token = None;
                        meeting.processing.partial_rescue_chunks.clear();
                        tx.save_meeting(meeting)?;
                    }
                    clear_receipt = match Queue::open_existing(tx.root())? {
                        Some(queue) => queue.clear_discarded_journal_recovery(
                            tx,
                            &job_id,
                            &journal,
                            partial.as_ref().map(|m| &m.id),
                            probe,
                        )?,
                        None => true,
                    };
                    return Ok(());
                }
                if !models.is_empty() {
                    learning::request_all(tx, models)?;
                }
                for prints in voiceprints {
                    tx.save_voiceprints(&prints)?;
                }
                for id in &meetings {
                    index.remove_meeting(tx, id)?;
                }
                if !meetings.is_empty() {
                    index.prune_vectors(tx)?;
                }
                // Their own pending removals end with them.
                let ended: Vec<Target> = meetings
                    .iter()
                    .flat_map(|id| [Target::Meeting(id.clone()), Target::Recording(id.clone())])
                    .collect();
                cleanup::clear_pending(tx, &ended)
            })?;
            // A migrated session entry can list a journal that the meeting ledger removed.
            report
                .left_in_place
                .retain(|item| cleanup::present_or_unknown(&item.path));
            if removed.is_deleted()
                && clear_receipt
                && let Err(error) = crate::activity::CleanupReceipt::RecordingRecovery
                    .clear_for_job(tx.library(), job_id.as_str())
            {
                tracing::warn!(
                    code = error.code(),
                    "discard completed; could not clear obsolete recording recovery Activity receipt"
                );
            }
            Ok(removed)
        })
    })?;
    report.complete = removed.is_deleted();
    if let Some(entry) = removed.pending() {
        report.meetings_deleted = 0;
        report.jobs_cancelled = 0;
        report.unpublished_removed = 0;
        report.failures = vec![entry.summary()];
        report.pending = Some(entry.clone());
    }
    Ok(report)
}

/// Retire only discard evidence for a legacy journal the owner removed.
pub fn retire_absent_legacy_discards(lib: &Library) -> Result<bool> {
    let Some(root) = lib.cleanup_profile() else {
        return Ok(false);
    };
    let absent = |entry: &PendingEntry| {
        entry.check_profile(lib).is_ok()
            && entry.discard_digest().is_some()
            && entry
                .clone()
                .for_profile(lib)
                .legacy_capture_folder()
                .is_some_and(|path| !cleanup::present_or_unknown(path))
    };
    if !cleanup::pending_entries(lib.root())?.iter().any(absent) {
        return Ok(false);
    }
    lib.write(|tx| {
        cleanup::fenced(lib.root(), || {
            let mut retired = Vec::new();
            for entry in cleanup::pending_entries(tx.root())?
                .into_iter()
                .filter(absent)
            {
                let Target::Session(session) = &entry.target else {
                    continue;
                };
                let expected = entry.discard_digest();
                let journal = session_dir(root, session)?;
                let matches_journal = entry
                    .clone()
                    .for_profile(lib)
                    .legacy_capture_folder()
                    .is_some_and(|path| {
                        path.file_name() == journal.file_name()
                            && path.parent().is_some_and(|parent| {
                                matches!(cleanup::canonical_if_present(parent), Ok(Some(path)) if path == root)
                            })
                    });
                if !matches_journal {
                    continue;
                }
                let markers = [
                    discard_intent_path(root, session)?,
                    discard_fence_path(root, session)?,
                ];
                if !cleanup::retire_discard_markers(root, markers, || {
                    bound_discard(root, session)?;
                    let digest = discard_digest(root, session)?;
                    Ok(digest.is_none_or(|digest| Some(digest) == expected)
                        && !cleanup::present(&journal)?)
                })? {
                    continue;
                }
                retired.push(entry.target);
            }
            if retired.is_empty() {
                return Ok(false);
            }
            crate::activity::CleanupReceipt::ManualJournal.publish(
                tx.library(),
                "Cleared the discard request for the recording folder you removed.".into(),
                &[],
            )?;
            cleanup::clear_pending(tx, &retired)?;
            Ok(true)
        })
    })
}

// ---- diagnostics ----

/// Where a committed deletion stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletionStage {
    /// The meeting folder is still in place (interrupted before the rename).
    FolderInPlace,
    /// The folder was renamed into `.deleted/` and is not removed yet.
    Staged,
    /// Only jobs, caches, a journal or the marker itself are left.
    Cleanup,
}

/// One committed deletion not finished; identifiers only.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PendingDeletion {
    pub meeting_id: MeetingId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub stage: DeletionStage,
    /// Jobs the deletion revoked whose folders it still removes.
    pub revoked_jobs: usize,
    pub created_at: DateTime<FixedOffset>,
}

/// What the lifecycle's fences leave pending, for `doctor` and `library
/// check`: identifiers and counts only (never titles, names, folder names
/// or paths). Try again runs the current operation for any pending removal.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct LifecycleDiagnosis {
    /// In marker file-name order.
    pub pending_deletions: Vec<PendingDeletion>,
    /// `.deleting/*.json` markers that do not read as one.
    pub unreadable_deletion_markers: usize,
    /// `.deleted/` entries no deletion marker accounts for.
    pub unaccounted_staged: usize,
    /// Recording sessions with a discard intent, sorted.
    pub pending_discards: Vec<String>,
    /// Meetings with a folder holding no `meeting.json`: a record attempt in
    /// flight or one that failed before publishing (an earlier title
    /// included). Sorted, deduplicated.
    pub unpublished_meetings: Vec<MeetingId>,
    /// Folders holding no `meeting.json` whose name ends in no meeting ID.
    pub unidentified_folders: usize,
    /// Removals waiting for Try again ([`cleanup::PENDING_FILE`]), by
    /// target.
    pub pending_cleanups: Vec<String>,
    /// What [`sweep_orphan_temps`] would remove: atomic-write temporaries
    /// of writers no longer alive, old enough, in the library root, the
    /// meeting, people, forget-tombstone, live-sidecar, index, queue and
    /// job folders, the deletion markers, the discard intents and the
    /// user's templates.
    pub orphan_temp_files: usize,
    #[serde(skip)]
    pub orphan_temp_targets: Vec<OrphanTemp>,
}

/// Reads the lifecycle state of `lib` and of `data_dir` (its journals and
/// templates) without changing anything (no lock: a snapshot that a
/// concurrent deletion or discard may already have moved on from).
pub fn diagnose(
    lib: &Library,
    data_dir: &Path,
    probe: &dyn ProcessProbe,
) -> Result<LifecycleDiagnosis> {
    let root = lib.root();
    let mut out = LifecycleDiagnosis {
        pending_discards: active_discard_intents(root, &journal_root(data_dir))?,
        ..LifecycleDiagnosis::default()
    };
    out.pending_cleanups = cleanup::pending_entries(root)?
        .iter()
        .map(|entry| entry.target.key())
        .collect();
    let mut marked = BTreeSet::new();
    let deleting = root.join(DELETING_DIR);
    for name in file_names(&deleting)? {
        let Some(stem) = name.strip_suffix(".json") else {
            continue;
        };
        let marker = match MeetingId::parse(stem).and_then(|id| read_marker(root, &id)) {
            Ok(Some(marker)) => marker,
            Ok(None) => continue,
            Err(_) => {
                out.unreadable_deletion_markers += 1;
                continue;
            }
        };
        let stage = deletion_stage(lib, &marker.meeting_id)?;
        marked.insert(marker.meeting_id.as_str().to_owned());
        out.pending_deletions.push(PendingDeletion {
            meeting_id: marker.meeting_id.clone(),
            session_id: marker.session_id.clone(),
            stage,
            revoked_jobs: marker.revoked.len(),
            created_at: marker.created_at,
        });
    }
    out.unaccounted_staged = file_names(&root.join(DELETED_DIR))?
        .iter()
        .filter(|name| !marked.contains(name.as_str()))
        .count();
    let mut unpublished = BTreeSet::new();
    for (folder, id) in folders_without_meeting(root)? {
        if contains_only_retained_audio(&folder)? {
            continue;
        }
        match id {
            Some(id) => {
                unpublished.insert(id);
            }
            None => out.unidentified_folders += 1,
        }
    }
    out.unpublished_meetings = unpublished.into_iter().collect();
    let mut groups = Vec::new();
    let mut lib_dirs = lib.temp_dirs()?;
    if let Some(queue) = Queue::open_existing(root)? {
        lib_dirs.extend(queue.temp_dirs()?);
    }
    if !lib_dirs.is_empty() {
        groups.push((root.to_path_buf(), lib_dirs));
    }
    groups.extend(lifecycle_temp_roots(root, data_dir)?);
    for (trusted_root, dirs) in groups {
        let Some(store) = cleanup::StoreRoot::open(&trusted_root)? else {
            continue;
        };
        for dir in dirs {
            let allow_root = trusted_root == root && dir == root;
            out.orphan_temp_targets
                .extend(orphan_temp_targets_in(&store, &dir, allow_root, probe)?);
        }
    }
    out.orphan_temp_files = out.orphan_temp_targets.len();
    Ok(out)
}

fn deletion_stage(lib: &Library, id: &MeetingId) -> Result<DeletionStage> {
    Ok(if lib.meeting_exists(id)? {
        DeletionStage::FolderInPlace
    } else if cleanup::present(&staged_path(lib.root(), id))? {
        DeletionStage::Staged
    } else {
        DeletionStage::Cleanup
    })
}

/// The entry names of `dir` that are valid UTF-8, sorted; none when it is
/// missing.
fn file_names(dir: &Path) -> Result<Vec<String>> {
    #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
    crate::library::note_month_listing();
    let mut names = Vec::new();
    for entry in cleanup::entries(dir)? {
        // inspected: BroScribe never writes a name that is not UTF-8
        if let Ok(name) = entry.file_name().into_string() {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

#[cfg(test)]
mod tests;
