//! Text-vector cache: `.index/vectors.sqlite` (plan §9.1).
//!
//! Vectors are derived data keyed by (text-model key, SHA-256 of a window's
//! text), so they survive `index rebuild` and a speaker or person rename
//! never needs a new embedding. Deleting `.index/` only costs recomputing
//! them. Vectors are stored L2-normalised as little-endian IEEE 754 `f16`
//! (schema version 2); legacy version 1 `f32` rows remain readable and are
//! converted in place in batches without re-embedding.
//!
//! The cache uses a rollback journal (not WAL) so search connections can
//! `ATTACH` it read-only without creating `-shm`/`-wal` files. Writes need
//! a [`WriteTx`] and are short: embeddings are computed before the lock is
//! taken.
//!
//! Like the index, the cache has an identity in `meta` (a random
//! `instance`, new whenever the cache is created or recreated, and a
//! `revision` every insert, prune or f32→f16 batch moves): semantic and
//! hybrid page cursors ([`super::PageCursor`]) are bound to it.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params};

use super::{BUSY_TIMEOUT, db, schema};
use crate::{Error, Library, Result, WriteTx, paths};

/// Relative to the library root.
pub const VECTORS_DB: &str = ".index/vectors.sqlite";

/// Version of the cache layout; unknown versions are dropped and recreated.
/// Version 1 (`f32`) upgrades in place to version 2 (`f16`).
pub(super) const CACHE_SCHEMA_VERSION: u32 = 2;

/// Legacy layout version (32-bit float blobs), upgraded in place to v2.
const LEGACY_F32_SCHEMA_VERSION: u32 = 1;

/// Rows converted per short write transaction during background v1→v2
/// `f32`→`f16` migration (~2 MiB per batch for 1024-d vectors).
const DEFAULT_F32_MIGRATION_BATCH: usize = 512;

/// Maximum `WITHOUT ROWID` row payload (`model` + `text_sha256` + `f16` vector)
/// kept inline on a 32 KiB page (limit 8,197 B). Wider rows (e.g. 4,096-d `f16`
/// = 8,192 B + keys) would spill a 32 KiB overflow page per row, so fresh and
/// compacted caches use 4 KiB pages above this cutoff.
const WIDE_PAGE_MAX_PAYLOAD_BYTES: usize = 8_000;
const LARGE_PAGE_SIZE: u32 = 32_768;
const SMALL_PAGE_SIZE: u32 = 4_096;

/// Minimum free disk headroom required alongside the current cache size
/// before running [`VectorCache::compact_migrated_cache`] (1 GiB, matching
/// the recording disk-warning threshold — 2× the 500 MiB stop limit).
pub const COMPACT_HEADROOM_BYTES: u64 = 1024 * 1024 * 1024;

const F32_MIGRATION_KEY: &str = "f32_migration";
const F32_MIGRATION_ROWS: &str = "rows";
const F32_MIGRATION_COMPACT: &str = "compact";

/// Outcome of [`VectorCache::compact_migrated_cache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactOutcome {
    /// Cache does not exist or is not waiting for compaction.
    NotNeeded,
    /// Rebuilt into a compacted file and swapped atomically into place.
    Compacted,
    /// Deferred cleanly without modifying `vectors.sqlite` (low disk space,
    /// active recording/writer, concurrent revision change, or locked file).
    Deferred,
}

/// Whether a read-only `ATTACH` can score blobs from `schema_version` `v`.
pub(super) fn is_readable_schema_version(v: &str) -> bool {
    v.parse::<u32>()
        .is_ok_and(|n| n == CACHE_SCHEMA_VERSION || n == LEGACY_F32_SCHEMA_VERSION)
}

const DDL: &str = "
CREATE TABLE IF NOT EXISTS meta(
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS vectors(
    model TEXT NOT NULL,
    text_sha256 TEXT NOT NULL,
    dim INTEGER NOT NULL,
    vector BLOB NOT NULL,
    PRIMARY KEY(model, text_sha256)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS vectors_text ON vectors(text_sha256);
";

/// A connection to the library's vector cache.
pub struct VectorCache {
    conn: Connection,
}

impl VectorCache {
    /// Path of the cache inside the library at `lib_root`.
    pub fn path(lib_root: &Path) -> PathBuf {
        lib_root.join(VECTORS_DB)
    }

    /// Opens the cache, creating `.index/`, the file and its tables when
    /// missing. A cache of another layout version is emptied, and a file
    /// that is not a readable database is deleted and recreated (it is
    /// derived data).
    pub fn open(lib_root: &Path) -> Result<Self> {
        Self::open_with_max_payload(lib_root, 0)
    }

    /// Opens the cache like [`Self::open`], sizing a newly created database
    /// from the first accepted `entries` batch so wide rows (such as 4,096-d
    /// `f16`) select 4 KiB pages instead of spilling a 32 KiB overflow page
    /// per row. Existing files are left unchanged.
    pub fn open_for_batch(
        lib_root: &Path,
        model: &str,
        entries: &[(String, Vec<f32>)],
    ) -> Result<Self> {
        Self::open_with_max_payload(lib_root, max_batch_payload_bytes(model, entries))
    }

    fn open_with_max_payload(lib_root: &Path, max_payload_bytes: usize) -> Result<Self> {
        let dir = lib_root.join(paths::INDEX_DIR);
        fs::create_dir_all(&dir).map_err(|e| Error::io_at(&dir, e))?;
        let path = Self::path(lib_root);
        match open_conn(&path, true, max_payload_bytes) {
            Ok(conn) => Ok(Self { conn }),
            Err(e)
                if matches!(
                    e.sqlite_error_code(),
                    Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
                ) =>
            {
                for p in [path.clone(), journal_path_for(&path)] {
                    match fs::remove_file(&p) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(Error::io_at(&p, e)),
                    }
                }
                open_conn(&path, true, max_payload_bytes)
                    .map(|conn| Self { conn })
                    .map_err(db)
            }
            Err(e) => Err(db(e)),
        }
    }

    /// Opens an existing initialized cache read-write without creating `.index/`
    /// or initializing a zero-byte file. Replays any hot rollback journal;
    /// returns `Ok(None)` when absent or empty (`page_count == 0`).
    fn open_existing(lib_root: &Path) -> Result<Option<Self>> {
        let path = Self::path(lib_root);
        let len = match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => meta.len(),
            _ => return Ok(None),
        };
        if len == 0 {
            return Ok(None);
        }
        match open_existing_conn(&path) {
            Ok(Some(conn)) => Ok(Some(Self { conn })),
            Ok(None) => Ok(None),
            Err(e) if e.sqlite_error_code() == Some(ErrorCode::CannotOpen) && !path.is_file() => {
                Ok(None)
            }
            Err(e) => Err(db(e)),
        }
    }

    /// Opens an existing initialized cache read-write without creating `.index/`
    /// or initializing an absent, zero-byte, empty (`page_count == 0`), or
    /// corrupt cache. Recreation of a corrupt cache is deferred to
    /// [`Self::open_for_batch`] once the first accepted batch is ready so its
    /// page size fits the model.
    pub(crate) fn open_if_initialized(lib_root: &Path) -> Result<Option<Self>> {
        let path = Self::path(lib_root);
        let len = match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => meta.len(),
            _ => return Ok(None),
        };
        if len == 0 {
            return Ok(None);
        }
        match open_existing_conn(&path) {
            Ok(Some(conn)) => Ok(Some(Self { conn })),
            Ok(None) => Ok(None),
            Err(e)
                if matches!(
                    e.sqlite_error_code(),
                    Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
                ) || (e.sqlite_error_code() == Some(ErrorCode::CannotOpen)
                    && !path.is_file()) =>
            {
                Ok(None)
            }
            Err(e) => Err(db(e)),
        }
    }

    /// Checks which of `hashes` are already present for `model` using a short
    /// read-only connection without taking `<library>/.lock`, migrating schema
    /// versions, or replaying rollback journals. For BroScribe's rollback-journal
    /// `vectors.sqlite` cache this creates no files (foreign WAL-mode databases
    /// in a writable directory are out of scope because SQLite can create
    /// WAL/SHM sidecars on read-only open). Returns an empty set when the cache
    /// is absent, empty, corrupt, incomplete, or needs recovery, leaving repair
    /// to the locked write path.
    pub fn present_readonly<'a>(
        lib_root: &Path,
        model: &str,
        hashes: impl IntoIterator<Item = &'a str>,
    ) -> Result<HashSet<String>> {
        let mut hashes = hashes.into_iter().peekable();
        if hashes.peek().is_none() {
            return Ok(HashSet::new());
        }
        let path = Self::path(lib_root);
        let len = match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => meta.len(),
            _ => return Ok(HashSet::new()),
        };
        if len == 0 {
            return Ok(HashSet::new());
        }
        let conn = match Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            Ok(conn) => conn,
            Err(e) if is_readonly_recovery(&e) || is_ignorable_readonly_error(&e) => {
                return Ok(HashSet::new());
            }
            Err(e) => return Err(db(e)),
        };
        conn.busy_timeout(BUSY_TIMEOUT).map_err(db)?;
        let version = match meta_get(&conn, "schema_version") {
            Ok(v) => v,
            Err(e) if is_readonly_recovery(&e) || is_ignorable_readonly_error(&e) => {
                return Ok(HashSet::new());
            }
            Err(e) => return Err(db(e)),
        };
        let compatible = matches!(
            version.as_deref().and_then(|v| v.parse::<u32>().ok()),
            Some(CACHE_SCHEMA_VERSION | LEGACY_F32_SCHEMA_VERSION)
        );
        if !compatible {
            return Ok(HashSet::new());
        }
        let mut stmt =
            match conn.prepare("SELECT 1 FROM vectors WHERE model = ?1 AND text_sha256 = ?2") {
                Ok(stmt) => stmt,
                Err(e) if is_readonly_recovery(&e) || is_ignorable_readonly_error(&e) => {
                    return Ok(HashSet::new());
                }
                Err(e) => return Err(db(e)),
            };
        let mut out = HashSet::new();
        for h in hashes {
            match stmt.exists(params![model, h]) {
                Ok(true) => {
                    out.insert(h.to_owned());
                }
                Ok(false) => {}
                Err(e) if is_readonly_recovery(&e) || is_ignorable_readonly_error(&e) => {
                    return Ok(HashSet::new());
                }
                Err(e) => return Err(db(e)),
            }
        }
        Ok(out)
    }

    /// Which of `hashes` have a vector for `model`.
    pub fn present<'a>(
        &self,
        model: &str,
        hashes: impl IntoIterator<Item = &'a str>,
    ) -> Result<HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT 1 FROM vectors WHERE model = ?1 AND text_sha256 = ?2")
            .map_err(db)?;
        let mut out = HashSet::new();
        for h in hashes {
            if stmt.exists(params![model, h]).map_err(db)? {
                out.insert(h.to_owned());
            }
        }
        Ok(out)
    }

    /// The stored vector, if any. Decodes both v2 `f16` and legacy v1 `f32` blobs.
    #[cfg(test)]
    pub(crate) fn get(&self, model: &str, text_sha256: &str) -> Result<Option<Vec<f32>>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT dim, vector FROM vectors WHERE model = ?1 AND text_sha256 = ?2")
            .map_err(db)?;
        let row: Option<(i64, Vec<u8>)> = stmt
            .query_row(params![model, text_sha256], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .map_err(db)?;
        row.map(|(dim, b)| {
            let dim = usize::try_from(dim)
                .map_err(|_| Error::Schema(format!("negative vector dim {dim}")))?;
            decode_vector(&b, dim)
        })
        .transpose()
    }

    /// [`Self::insert_owned`] of borrowed entries.
    #[cfg(test)]
    pub(crate) fn insert(
        &mut self,
        tx: &WriteTx<'_>,
        model: &str,
        entries: &[(String, Vec<f32>)],
    ) -> Result<usize> {
        self.insert_owned(tx, model, entries.to_vec())
    }

    /// Stores `(text hash, vector)` pairs for `model` in one transaction,
    /// L2-normalising each vector; existing entries are replaced. Empty or
    /// non-finite vectors are refused. No-op empty batches skip writing and
    /// preserve active semantic page cursors.
    pub fn insert_owned(
        &mut self,
        _tx: &WriteTx<'_>,
        model: &str,
        entries: Vec<(String, Vec<f32>)>,
    ) -> Result<usize> {
        if model.is_empty() {
            return Err(Error::InvalidInput("empty text-model key".into()));
        }
        if entries.is_empty() {
            return Ok(0);
        }
        let count = entries.len();
        let mut byte_buf = Vec::new();
        let t = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db)?;
        {
            let mut stmt = t
                .prepare_cached(
                    "INSERT OR REPLACE INTO vectors(model, text_sha256, dim, vector)
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(db)?;
            for (hash, mut v) in entries {
                if v.is_empty() || v.iter().any(|x| !x.is_finite()) {
                    return Err(Error::Inference(format!(
                        "text model {model} returned an empty or non-finite vector"
                    )));
                }
                normalize(&mut v);
                encode_vector_into(&v, &mut byte_buf);
                stmt.execute(params![
                    model,
                    hash,
                    i64::try_from(v.len()).unwrap_or(i64::MAX),
                    byte_buf.as_slice()
                ])
                .map_err(db)?;
            }
        }
        schema::bump_revision(&t)?;
        t.commit().map_err(db)?;
        Ok(count)
    }

    /// Deletes every entry (any model) whose `text_sha256` does not appear in
    /// the `windows` table of `index_path`, using a read-only `ATTACH` and an
    /// in-SQLite covering-index `EXCEPT` against `idx.windows(text_sha256)`
    /// (`windows_text`), so large libraries never allocate a full `HashSet` of
    /// window hashes in RAM and never take a WAL write lock on `index_path`.
    pub(crate) fn prune_against_index(
        &mut self,
        _tx: &WriteTx<'_>,
        index_path: &Path,
    ) -> Result<usize> {
        if !index_path.is_file() {
            return Err(Error::NotFound(index_path.display().to_string()));
        }
        self.conn
            .execute("ATTACH DATABASE ?1 AS idx", [readonly_uri(index_path)])
            .map_err(db)?;
        let result = (|| {
            // Check before acquiring a write transaction so no-op prunes avoid
            // locking and fsyncing. `open_conn` always creates `vectors_text`
            // and writer opens always create `windows_text`.
            let has_stale: bool = self
                .conn
                .query_row(
                    "SELECT EXISTS(
                         SELECT text_sha256 FROM main.vectors INDEXED BY vectors_text
                         EXCEPT
                         SELECT text_sha256 FROM idx.windows INDEXED BY windows_text
                     )",
                    [],
                    |r| r.get(0),
                )
                .map_err(db)?;
            if !has_stale {
                return Ok(0);
            }
            let t = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db)?;
            let removed = t
                .execute(
                    "DELETE FROM main.vectors
                     WHERE text_sha256 IN (
                         SELECT text_sha256 FROM main.vectors INDEXED BY vectors_text
                         EXCEPT
                         SELECT text_sha256 FROM idx.windows INDEXED BY windows_text
                     )",
                    [],
                )
                .map_err(db)?;
            if removed > 0 {
                schema::bump_revision(&t)?;
            }
            t.commit().map_err(db)?;
            Ok(removed)
        })();
        let _ = self.conn.execute("DETACH DATABASE idx", []);
        result
    }

    /// Whether `.index/vectors.sqlite` has legacy v1 `f32` rows waiting to be
    /// converted to `f16`, or a hot rollback journal needing a read-write open
    /// to replay. Read-only: takes no library lock, never creates files and
    /// never writes. Returns `false` when only compaction remains.
    pub fn needs_f32_conversion(lib_root: &Path) -> Result<bool> {
        let path = Self::path(lib_root);
        if !path.is_file() {
            return Ok(false);
        }
        let conn = match Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            Ok(conn) => conn,
            Err(e) if is_readonly_recovery(&e) => return Ok(true),
            Err(e) if is_ignorable_readonly_error(&e) => return Ok(false),
            Err(e) => return Err(db(e)),
        };
        conn.busy_timeout(BUSY_TIMEOUT).map_err(db)?;
        let version = match meta_get(&conn, "schema_version") {
            Ok(v) => v,
            Err(e) if is_readonly_recovery(&e) => return Ok(true),
            Err(e) if is_ignorable_readonly_error(&e) => return Ok(false),
            Err(e) => return Err(db(e)),
        };
        match version.as_deref().and_then(|v| v.parse::<u32>().ok()) {
            Some(LEGACY_F32_SCHEMA_VERSION) => {
                match conn.query_row("SELECT EXISTS(SELECT 1 FROM vectors)", [], |r| r.get(0)) {
                    Ok(has_rows) => Ok(has_rows),
                    Err(e) if is_readonly_recovery(&e) => Ok(true),
                    Err(e) if is_ignorable_readonly_error(&e) => Ok(false),
                    Err(e) => Err(db(e)),
                }
            }
            Some(CACHE_SCHEMA_VERSION) => match meta_get(&conn, F32_MIGRATION_KEY) {
                Ok(v) => Ok(v.as_deref() == Some(F32_MIGRATION_ROWS)),
                Err(e) if is_readonly_recovery(&e) => Ok(true),
                Err(e) if is_ignorable_readonly_error(&e) => Ok(false),
                Err(e) => Err(db(e)),
            },
            _ => Ok(false),
        }
    }

    /// Whether `.index/vectors.sqlite` has finished `f32`→`f16` row conversion
    /// and is waiting for idle, headroom-gated compaction. Read-only: takes no
    /// library lock and creates nothing.
    #[cfg(any(test, feature = "test-support"))]
    pub fn needs_compaction(lib_root: &Path) -> Result<bool> {
        Ok(matches!(
            open_compact_state(&Self::path(lib_root), BUSY_TIMEOUT)?,
            CompactProbe::Ready(..)
        ))
    }

    /// Converts up to `limit` legacy `f32` rows (`length(vector) = dim * 4`)
    /// to IEEE 754 `f16` (`dim * 2` bytes) in one short `Immediate`
    /// transaction, advancing the in-memory primary-key `cursor`.
    ///
    /// Returns `(converted, has_more)`. Bumps the cache `revision` only when
    /// at least one row changes, so no-op calls preserve active semantic/hybrid
    /// cursors. Once no `f32` rows remain (`!has_more`), records
    /// `meta.f32_migration = 'compact'` in the same transaction and returns
    /// without running `VACUUM` (compaction runs separately via
    /// [`Self::compact_migrated_cache`]).
    pub fn convert_f32_batch(
        &mut self,
        _tx: &WriteTx<'_>,
        limit: usize,
        cursor: &mut Option<(String, String)>,
    ) -> Result<(usize, bool)> {
        if limit == 0
            || meta_get(&self.conn, F32_MIGRATION_KEY)
                .map_err(db)?
                .as_deref()
                != Some(F32_MIGRATION_ROWS)
        {
            *cursor = None;
            return Ok((0, false));
        }

        let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let t = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db)?;
        let mut rows: Vec<(String, String, Vec<u8>)> = {
            // Two queries so SQLite uses a PRIMARY KEY seek instead of a scan.
            let (sql, params): (&str, Vec<&dyn rusqlite::ToSql>) = match cursor.as_ref() {
                Some((cm, ch)) => (
                    "SELECT model, text_sha256, vector FROM vectors
                     WHERE (model, text_sha256) > (?1, ?2) AND dim > 0 AND length(vector) = dim * 4
                     ORDER BY model, text_sha256 LIMIT ?3",
                    vec![cm, ch, &fetch_limit],
                ),
                None => (
                    "SELECT model, text_sha256, vector FROM vectors
                     WHERE dim > 0 AND length(vector) = dim * 4
                     ORDER BY model, text_sha256 LIMIT ?1",
                    vec![&fetch_limit],
                ),
            };
            let mut stmt = t.prepare_cached(sql).map_err(db)?;
            stmt.query_map(params.as_slice(), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .map_err(db)?
                .collect::<rusqlite::Result<_>>()
                .map_err(db)?
        };

        let has_more = rows.len() > limit;
        if has_more {
            rows.truncate(limit);
        }
        let converted = rows.len();
        let mut byte_buf = Vec::new();
        let mut last_key: Option<(String, String)> = None;
        {
            let mut update = t
                .prepare_cached(
                    "UPDATE vectors SET vector = ?3 WHERE model = ?1 AND text_sha256 = ?2",
                )
                .map_err(db)?;
            for (model, hash, blob) in rows {
                f32_blob_to_f16_into(&blob, &mut byte_buf);
                update
                    .execute(params![model, hash, byte_buf.as_slice()])
                    .map_err(db)?;
                last_key = Some((model, hash));
            }
        }

        if !has_more {
            t.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                [F32_MIGRATION_KEY, F32_MIGRATION_COMPACT],
            )
            .map_err(db)?;
        }
        if converted > 0 {
            schema::bump_revision(&t)?;
        }
        t.commit().map_err(db)?;

        *cursor = if has_more { last_key } else { None };
        Ok((converted, has_more))
    }

    /// Converts legacy `f32` vectors to `f16` in short batches (or replays a
    /// hot rollback journal), yielding the library writer lock between turns
    /// so recordings and edits go first. `max_batches = Some(n)` caps work per
    /// call while preserving `cursor` for the next call; `None` converts until
    /// done. Never calls an embedding model or remote provider, and never runs
    /// `VACUUM` (call [`Self::compact_migrated_cache`] separately).
    pub fn convert_f32_in_turns(
        lib: &Library,
        max_batches: Option<usize>,
        cursor: &mut Option<(String, String)>,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<usize> {
        if max_batches == Some(0) || !Self::needs_f32_conversion(lib.root())? {
            *cursor = None;
            return Ok(0);
        }
        let interrupted = || Error::Service {
            code: "interrupted",
            message: "search vector migration was interrupted; completed batches were kept".into(),
        };
        let mut total = 0usize;
        let mut batches = 0usize;
        loop {
            if cancelled() {
                return Err(interrupted());
            }
            let (converted, has_more) = lib.write_batch_turn(|tx| {
                if cancelled() {
                    return Err(interrupted());
                }
                let Some(mut cache) = Self::open_existing(tx.root())? else {
                    *cursor = None;
                    return Ok((0, false));
                };
                cache.convert_f32_batch(tx, DEFAULT_F32_MIGRATION_BATCH, cursor)
            })?;
            total += converted;
            batches += 1;
            if !has_more {
                *cursor = None;
                break;
            }
            if max_batches.is_some_and(|cap| batches >= cap) {
                break;
            }
        }
        Ok(total)
    }

    /// Reclaims half-empty B-tree and freed pages after `f32`→`f16` conversion
    /// via a non-blocking, headroom-gated `VACUUM INTO` outside `<library>/.lock`,
    /// followed by a brief revision-checked atomic handoff under `write_batch_turn`.
    ///
    /// Keeps concurrent read-only searches online throughout, writes zero temp
    /// files to `/tmp` (`temp_store = MEMORY`), checks
    /// `free_disk_bytes >= file_bytes + COMPACT_HEADROOM_BYTES` on `.index/`
    /// and every path in `extra_space_paths`, skips publishing any copy that
    /// did not shrink, and yields cleanly (`CompactOutcome::Deferred`) whenever
    /// `should_defer()` becomes true, another writer takes `.lock`,
    /// `revision`/`instance` changes before handoff, or Windows denies rename
    /// over an active reader.
    pub fn compact_migrated_cache(
        lib: &Library,
        free_disk_bytes: impl Fn(&Path) -> Result<u64>,
        extra_space_paths: &[&Path],
        should_defer: impl FnMut() -> bool,
        cancelled: impl FnMut() -> bool,
    ) -> Result<CompactOutcome> {
        Self::compact_migrated_cache_inner(
            lib,
            free_disk_bytes,
            extra_space_paths,
            should_defer,
            cancelled,
            || {},
        )
    }

    fn compact_migrated_cache_inner(
        lib: &Library,
        free_disk_bytes: impl Fn(&Path) -> Result<u64>,
        extra_space_paths: &[&Path],
        mut should_defer: impl FnMut() -> bool,
        mut cancelled: impl FnMut() -> bool,
        before_handoff: impl FnOnce(),
    ) -> Result<CompactOutcome> {
        let path = Self::path(lib.root());
        let (conn, (before_instance, before_revision, before_page_size)) =
            match open_compact_state(&path, BUSY_TIMEOUT)? {
                CompactProbe::Ready(conn, state) => (conn, state),
                CompactProbe::NotNeeded => return Ok(CompactOutcome::NotNeeded),
                CompactProbe::Deferred => return Ok(CompactOutcome::Deferred),
            };
        let index_dir = lib.root().join(paths::INDEX_DIR);
        let interrupted = || Error::Service {
            code: "interrupted",
            message: "search vector compaction was interrupted".into(),
        };
        if cancelled() {
            return Err(interrupted());
        }
        let mut writer_probe = crate::lock::WriterProbe::new(lib.root());
        if should_defer() || writer_probe.is_active() {
            return Ok(CompactOutcome::Deferred);
        }

        let file_bytes = match fs::metadata(&path) {
            Ok(meta) => meta.len(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(CompactOutcome::NotNeeded);
            }
            Err(e) => return Err(Error::io_at(&path, e)),
        };
        let required = file_bytes.saturating_add(COMPACT_HEADROOM_BYTES);
        for check_path in
            std::iter::once(index_dir.as_path()).chain(extra_space_paths.iter().copied())
        {
            match free_disk_bytes(check_path) {
                Ok(free) if free >= required => {}
                _ => return Ok(CompactOutcome::Deferred),
            }
        }

        // `synchronous = OFF` avoids holding the SHARED read lock across
        // `VACUUM INTO`'s commit fsync; `staged` is flushed via `fsutil::sync_file`
        // after dropping `conn`.
        conn.execute_batch(
            "PRAGMA cache_size = -65536; PRAGMA temp_store = MEMORY; PRAGMA synchronous = OFF;",
        )
        .map_err(db)?;
        let mut staged: Option<StagedFile> = None;
        let mut aborted_cancelled = false;
        let mut aborted_deferred = false;
        let vacuum_res = with_progress_handler(
            &conn,
            4096,
            || {
                if cancelled() {
                    aborted_cancelled = true;
                    true
                } else if should_defer() || writer_probe.is_active() {
                    aborted_deferred = true;
                    true
                } else {
                    false
                }
            },
            || -> Result<rusqlite::Result<()>> {
                if before_page_size < i64::from(LARGE_PAGE_SIZE) {
                    // 32 KiB WITHOUT ROWID pages hold <= 8,197 B inline; wider
                    // rows (e.g. 4,096-d f16 = 8,192 B + key) spill a 32 KiB
                    // overflow page each.
                    let max_payload: i64 = match conn.query_row(
                        "SELECT COALESCE(MAX(octet_length(model) + octet_length(text_sha256) + length(vector)), 0)
                         FROM vectors",
                        [],
                        |r| r.get(0),
                    ) {
                        Ok(n) => n,
                        Err(e) => return Ok(Err(e)),
                    };
                    if max_payload <= WIDE_PAGE_MAX_PAYLOAD_BYTES as i64
                        && let Err(e) =
                            conn.execute_batch(&format!("PRAGMA page_size = {LARGE_PAGE_SIZE};"))
                    {
                        return Ok(Err(e));
                    }
                }
                let file = StagedFile::create_private(&index_dir, "vectors.sqlite")?;
                let Some(staged_str) = file.path.to_str().map(str::to_owned) else {
                    return Ok(Ok(()));
                };
                staged = Some(file);
                Ok(conn.execute("VACUUM INTO ?1", [&staged_str]).map(|_| ()))
            },
        );
        drop(conn);
        match vacuum_res? {
            Ok(()) => {}
            Err(e) if e.sqlite_error_code() == Some(ErrorCode::OperationInterrupted) => {
                return if aborted_cancelled {
                    Err(interrupted())
                } else {
                    Ok(CompactOutcome::Deferred)
                };
            }
            Err(e) if is_busy_error(&e) => return Ok(CompactOutcome::Deferred),
            Err(e) => return Err(db(e)),
        }
        let Some(mut staged) = staged else {
            return Ok(CompactOutcome::Deferred);
        };
        if aborted_cancelled || cancelled() {
            return Err(interrupted());
        }
        if aborted_deferred || should_defer() || writer_probe.is_active() {
            return Ok(CompactOutcome::Deferred);
        }

        // Clear `f32_migration` on the staged copy before checking final size.
        clear_f32_migration(&staged.path, BUSY_TIMEOUT, true).map_err(db)?;
        let staged_bytes = fs::metadata(&staged.path)
            .map_err(|e| Error::io_at(&staged.path, e))?
            .len();
        let shrank = staged_bytes < file_bytes;
        if shrank {
            // Open writable so Windows `FlushFileBuffers` works.
            let f = fs::OpenOptions::new()
                .write(true)
                .open(&staged.path)
                .map_err(|e| Error::io_at(&staged.path, e))?;
            crate::fsutil::sync_file(&f).map_err(|e| Error::io_at(&staged.path, e))?;
        }

        before_handoff();

        if cancelled() {
            return Err(interrupted());
        }
        if should_defer() || writer_probe.is_active() {
            return Ok(CompactOutcome::Deferred);
        }
        drop(writer_probe);

        let handoff = lib.write_batch_turn(|tx| {
            if cancelled() {
                return Err(interrupted());
            }
            if should_defer() {
                return Ok(CompactOutcome::Deferred);
            }
            let live_path = Self::path(tx.root());
            // Duration::ZERO defers immediately on external SQLite locks instead
            // of holding `.lock` for 5 s; the RO handle drops before rename/write.
            let matches = match open_compact_state(&live_path, Duration::ZERO)? {
                CompactProbe::Ready(_check, (inst, rev, _)) => {
                    inst == before_instance && rev == before_revision
                }
                CompactProbe::NotNeeded => return Ok(CompactOutcome::NotNeeded),
                CompactProbe::Deferred => return Ok(CompactOutcome::Deferred),
            };
            if !matches {
                return Ok(CompactOutcome::Deferred);
            }
            if !shrank {
                // Never publish a larger file; clear `f32_migration` in place so
                // future passes don't retry forever.
                return match clear_f32_migration(&live_path, Duration::ZERO, false) {
                    Ok(()) => Ok(CompactOutcome::NotNeeded),
                    Err(e) if is_busy_error(&e) => Ok(CompactOutcome::Deferred),
                    Err(e) => Err(db(e)),
                };
            }
            match fs::rename(&staged.path, &live_path) {
                Ok(()) => {
                    staged.disarm();
                    if let Err(e) = crate::fsutil::sync_dir(&index_dir) {
                        tracing::warn!(
                            code = e.code(),
                            "syncing index directory after vector compaction"
                        );
                    }
                    Ok(CompactOutcome::Compacted)
                }
                Err(e) if is_windows_rename_busy(&e) => Ok(CompactOutcome::Deferred),
                Err(e) => Err(Error::io_at(&live_path, e)),
            }
        });
        match handoff {
            Ok(outcome) => Ok(outcome),
            Err(Error::LibraryBusy(_)) => Ok(CompactOutcome::Deferred),
            Err(e) => Err(e),
        }
    }

    /// Number of entries for `model`, or for every model with `None`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn count(&self, model: Option<&str>) -> Result<usize> {
        let n: i64 = match model {
            Some(m) => {
                self.conn
                    .query_row("SELECT count(*) FROM vectors WHERE model = ?1", [m], |r| {
                        r.get(0)
                    })
            }
            None => self
                .conn
                .query_row("SELECT count(*) FROM vectors", [], |r| r.get(0)),
        }
        .map_err(db)?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// Stored `meta.schema_version`, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn schema_version(&self) -> Result<Option<String>> {
        meta_get(&self.conn, "schema_version").map_err(db)
    }

    /// Number of rows whose blob is not `dim * 2` bytes (`f16`), for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn count_non_f16(&self) -> Result<usize> {
        let n: i64 = self
            .conn
            .query_row(
                "SELECT count(*) FROM vectors WHERE length(vector) != dim * 2",
                [],
                |r| r.get(0),
            )
            .map_err(db)?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// Writes a genuine legacy v1 (`f32`) `.index/vectors.sqlite`, for tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn seed_v1_f32_for_test(lib_root: &Path, entries: &[(&str, &str, Vec<f32>)]) {
        let path = Self::path(lib_root);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(journal_path_for(&path));
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA page_size = 32768;
             PRAGMA journal_mode = DELETE;
             PRAGMA synchronous = OFF;",
        )
        .unwrap();
        conn.execute_batch(DDL).unwrap();
        conn.execute(
            "INSERT INTO meta(key, value) VALUES ('schema_version', '1'), ('instance', ?1), ('revision', '3')",
            ["a".repeat(32)],
        )
        .unwrap();
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        {
            let mut stmt = conn
                .prepare(
                    "INSERT INTO vectors(model, text_sha256, dim, vector) VALUES (?1, ?2, ?3, ?4)",
                )
                .unwrap();
            for (model, hash, mut v) in entries.iter().cloned() {
                normalize(&mut v);
                let mut blob = Vec::with_capacity(v.len() * 4);
                for x in &v {
                    blob.extend_from_slice(&x.to_le_bytes());
                }
                stmt.execute(params![model, hash, v.len() as i64, blob])
                    .unwrap();
            }
        }
        conn.execute_batch("COMMIT").unwrap();
    }

    /// Creates a genuine synced hot rollback journal on `lib_root`'s
    /// `.index/vectors.sqlite` (leaving `vectors.sqlite-journal` beside dirty
    /// pages) by spilling an uncommitted transaction on a scratch copy.
    #[cfg(any(test, feature = "test-support"))]
    pub fn seed_hot_rollback_journal_for_test(
        lib_root: &Path,
        entries: &[(&str, &str, Vec<f32>)],
        already_v2: bool,
    ) {
        let scratch = tempfile::tempdir().unwrap();
        let src_path = Self::path(scratch.path());
        fs::create_dir_all(src_path.parent().unwrap()).unwrap();
        let mut all: Vec<(String, String, Vec<f32>)> = entries
            .iter()
            .map(|(m, h, v)| ((*m).to_owned(), (*h).to_owned(), v.clone()))
            .collect();
        // Ensure enough pages exist to spill dirty pages into the rollback journal.
        for i in 0..35usize {
            let mut v = vec![0.0f32; 1024];
            v[i % 1024] = 1.0;
            all.push(("z-pad".to_owned(), format!("pad-{i:04}"), v));
        }
        if already_v2 {
            let lib = Library::open(scratch.path()).unwrap();
            let mut cache = Self::open(lib.root()).unwrap();
            lib.write(|tx| {
                for (model, hash, v) in &all {
                    cache.insert_owned(tx, model, vec![(hash.clone(), v.clone())])?;
                }
                Ok(())
            })
            .unwrap();
        } else {
            let borrowed: Vec<(&str, &str, Vec<f32>)> = all
                .iter()
                .map(|(m, h, v)| (m.as_str(), h.as_str(), v.clone()))
                .collect();
            Self::seed_v1_f32_for_test(scratch.path(), &borrowed);
            let _ = Self::open(scratch.path()).unwrap();
        }
        let conn = Connection::open(&src_path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = DELETE;
             PRAGMA synchronous = FULL;
             PRAGMA cache_size = 1;
             BEGIN IMMEDIATE;",
        )
        .unwrap();
        let replacement = vec![0x3Cu8; 2048];
        for i in 0..30usize {
            conn.execute(
                "UPDATE vectors SET vector = ?1 WHERE model = 'z-pad' AND text_sha256 = ?2",
                params![&replacement, format!("pad-{i:04}")],
            )
            .unwrap();
        }
        let src_journal = journal_path_for(&src_path);
        assert!(
            fs::metadata(&src_journal).unwrap().len() > 512,
            "expected a synced non-empty rollback journal"
        );
        let dst_path = Self::path(lib_root);
        fs::create_dir_all(dst_path.parent().unwrap()).unwrap();
        fs::write(&dst_path, fs::read(&src_path).unwrap()).unwrap();
        fs::write(journal_path_for(&dst_path), fs::read(&src_journal).unwrap()).unwrap();
        conn.execute_batch("ROLLBACK;").unwrap();
    }

    /// Installs a `BEFORE UPDATE` trigger on `vectors` so `convert_f32_batch`
    /// fails with a non-cancellation database error while fresh `INSERT`s still
    /// succeed, for regression tests across Unix and Windows.
    #[cfg(any(test, feature = "test-support"))]
    pub fn install_update_blocker_for_test(lib_root: &Path) {
        let conn = Connection::open(Self::path(lib_root)).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER IF NOT EXISTS fail_vector_update BEFORE UPDATE ON vectors
             BEGIN SELECT RAISE(ABORT, 'simulated conversion error'); END;",
        )
        .unwrap();
    }

    /// Removes the trigger installed by [`Self::install_update_blocker_for_test`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn remove_update_blocker_for_test(lib_root: &Path) {
        let conn = Connection::open(Self::path(lib_root)).unwrap();
        conn.execute_batch("DROP TRIGGER IF EXISTS fail_vector_update;")
            .unwrap();
    }
}

/// Converts a 32-bit float to IEEE 754 binary16 (`f16`) bits using
/// round-to-nearest-ties-to-even (matching hardware `fcvt`/`vcvtps2ph`).
pub(super) fn f32_to_f16(x: f32) -> u16 {
    let bits = x.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32;
    let mant = bits & 0x007F_FFFF;
    if exp == 0xFF {
        return if mant != 0 {
            sign | 0x7E00 | ((mant >> 13) as u16)
        } else {
            sign | 0x7C00
        };
    }
    if exp >= 143 {
        return sign | 0x7C00;
    }
    if exp <= 112 {
        // Subnormal f16 (|x| < 2^-14) or underflow to ±0 (|x| <= 2^-25).
        if exp < 102 {
            return sign;
        }
        let shift = (126 - exp) as u32;
        let full_mant = 0x0080_0000 | mant;
        let round_bias = ((1u32 << (shift - 1)) - 1) + ((full_mant >> shift) & 1);
        return sign | (((full_mant + round_bias) >> shift) as u16);
    }
    let e16 = (exp - 112) as u32;
    let round_bias = 0x0FFF + ((mant >> 13) & 1);
    sign | (((e16 << 10) + ((mant + round_bias) >> 13)) as u16)
}

/// Converts IEEE 754 binary16 (`f16`) bits to an exact 32-bit float.
pub(super) fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h & 0x8000) as u32) << 16;
    let exp = (h >> 10) & 0x1F;
    let mant = (h & 0x03FF) as u32;
    match exp {
        0 => {
            if mant == 0 {
                f32::from_bits(sign)
            } else {
                let shift = mant.leading_zeros() - 21;
                let mant_norm = (mant << shift) & 0x03FF;
                let exp32 = 113 - shift;
                f32::from_bits(sign | (exp32 << 23) | (mant_norm << 13))
            }
        }
        0x1F => {
            let mant32 = if mant == 0 {
                0
            } else {
                0x0040_0000 | (mant << 13)
            };
            f32::from_bits(sign | 0x7F80_0000 | mant32)
        }
        _ => {
            let exp32 = (exp as u32) + 112;
            f32::from_bits(sign | (exp32 << 23) | (mant << 13))
        }
    }
}

/// Little-endian IEEE 754 `f16`s.
#[cfg(test)]
fn encode_vector(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_vector_into(v, &mut out);
    out
}

/// Legacy v1 little-endian `f32` encoding, kept for migration tests.
#[cfg(test)]
fn encode_f32_vector(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out
}

fn encode_vector_into(v: &[f32], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(v.len() * 2);
    for &x in v {
        out.extend_from_slice(&f32_to_f16(x).to_le_bytes());
    }
}

fn f32_blob_to_f16_into(blob: &[u8], out: &mut Vec<u8>) {
    let (chunks, _) = blob.as_chunks::<4>();
    out.clear();
    out.reserve(chunks.len() * 2);
    for &c in chunks {
        let h = f32_to_f16(f32::from_le_bytes(c));
        out.extend_from_slice(&h.to_le_bytes());
    }
}

/// Inverse of [`encode_vector`] (v2 `f16`) and legacy v1 `f32`.
#[cfg(test)]
fn decode_vector(b: &[u8], dim: usize) -> Result<Vec<f32>> {
    if dim.checked_mul(2) == Some(b.len()) {
        Ok(b.as_chunks::<2>()
            .0
            .iter()
            .map(|&c| f16_to_f32(u16::from_le_bytes(c)))
            .collect())
    } else if dim.checked_mul(4) == Some(b.len()) {
        Ok(b.as_chunks::<4>()
            .0
            .iter()
            .map(|&c| f32::from_le_bytes(c))
            .collect())
    } else {
        Err(Error::Schema(format!(
            "vector blob of {} bytes does not match dim {dim} as f16 or f32",
            b.len()
        )))
    }
}

/// Scales `v` to unit length (left as is when all zeros).
pub fn normalize(v: &mut [f32]) {
    // Both the square of a finite component and the norm can exceed f32.
    let norm = v.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>().sqrt();
    if norm > 0.0 {
        for x in v {
            *x = (f64::from(*x) / norm) as f32;
        }
    }
}

/// Dot product of the stored (unit) blob with the unit query `q`; `None`
/// when the blob length matches neither `f16` (`q.len() * 2`) nor legacy v1
/// `f32` (`q.len() * 4`). Callers that read from `vectors` filter by
/// `dim = q.len()` so a `2*D`-dim `f16` blob can never alias a `D`-dim `f32`
/// query. Uses explicit NEON (aarch64) or AVX2+FMA(+F16C) (x86_64)
/// intrinsics with unaligned loads and an 8-lane scalar fallback.
pub(super) fn dot_blob(blob: &[u8], q: &[f32]) -> Option<f32> {
    let score = if blob.len() == q.len() * 2 {
        #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
        {
            // SAFETY: Base ARMv8.0 NEON (including `fcvtl`/`fcvtl2`) is
            // mandatory on aarch64; `blob.len() == q.len() * 2` was verified
            // above and all blob loads use unaligned `vld1q_u8`/`vld1_u8`.
            unsafe { dot_blob_f16_neon(blob, q) }
        }
        #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
        {
            if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("fma")
                && std::arch::is_x86_feature_detected!("f16c")
            {
                // SAFETY: AVX2+FMA+F16C detected at runtime;
                // `blob.len() == q.len() * 2` verified above and all loads
                // are unaligned.
                unsafe { dot_blob_f16_avx2(blob, q) }
            } else {
                dot_blob_f16_scalar(blob, q)
            }
        }
        #[cfg(not(any(
            all(target_arch = "aarch64", target_endian = "little"),
            all(target_arch = "x86_64", target_endian = "little"),
        )))]
        {
            dot_blob_f16_scalar(blob, q)
        }
    } else if blob.len() == q.len() * 4 {
        dot_blob_f32_scalar(blob, q)
    } else {
        return None;
    };
    score.is_finite().then_some(score)
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[target_feature(enable = "neon")]
unsafe fn dot_blob_f16_neon(blob: &[u8], q: &[f32]) -> f32 {
    use std::arch::aarch64::{
        vaddq_f32, vaddvq_f32, vcvt_f32_f16, vcvt_high_f32_f16, vdupq_n_f32, vfmaq_f32,
        vget_low_f16, vld1_u8, vld1q_f32, vld1q_u8, vreinterpret_f16_u8, vreinterpretq_f16_u8,
    };

    debug_assert_eq!(blob.len(), q.len() * 2);
    let n = q.len();
    let mut i = 0usize;
    let b_ptr = blob.as_ptr();
    let q_ptr = q.as_ptr();
    let mut a0 = vdupq_n_f32(0.0);
    let mut a1 = vdupq_n_f32(0.0);
    let mut a2 = vdupq_n_f32(0.0);
    let mut a3 = vdupq_n_f32(0.0);
    while i + 16 <= n {
        // SAFETY: `i + 16 <= n` guarantees `blob` has `(i + 16) * 2` bytes and
        // `q` has `i + 16` floats; `vld1q_u8` accepts 1-byte alignment.
        unsafe {
            let h01 = vreinterpretq_f16_u8(vld1q_u8(b_ptr.add(i * 2)));
            let h23 = vreinterpretq_f16_u8(vld1q_u8(b_ptr.add((i + 8) * 2)));
            a0 = vfmaq_f32(a0, vcvt_f32_f16(vget_low_f16(h01)), vld1q_f32(q_ptr.add(i)));
            a1 = vfmaq_f32(a1, vcvt_high_f32_f16(h01), vld1q_f32(q_ptr.add(i + 4)));
            a2 = vfmaq_f32(
                a2,
                vcvt_f32_f16(vget_low_f16(h23)),
                vld1q_f32(q_ptr.add(i + 8)),
            );
            a3 = vfmaq_f32(a3, vcvt_high_f32_f16(h23), vld1q_f32(q_ptr.add(i + 12)));
        }
        i += 16;
    }
    while i + 4 <= n {
        unsafe {
            let h0 = vreinterpret_f16_u8(vld1_u8(b_ptr.add(i * 2)));
            a0 = vfmaq_f32(a0, vcvt_f32_f16(h0), vld1q_f32(q_ptr.add(i)));
        }
        i += 4;
    }
    let mut sum = vaddvq_f32(vaddq_f32(vaddq_f32(a0, a1), vaddq_f32(a2, a3)));
    let (chunks, _) = blob.as_chunks::<2>();
    while i < n {
        sum += f16_to_f32(u16::from_le_bytes(chunks[i])) * q[i];
        i += 1;
    }
    sum
}

#[cfg(all(target_arch = "x86_64", target_endian = "little"))]
#[target_feature(enable = "avx2,fma,f16c")]
unsafe fn dot_blob_f16_avx2(blob: &[u8], q: &[f32]) -> f32 {
    use std::arch::x86_64::{
        __m128i, _mm_add_ps, _mm_add_ss, _mm_cvtss_f32, _mm_loadu_si128, _mm_movehl_ps,
        _mm_shuffle_ps, _mm256_add_ps, _mm256_castps256_ps128, _mm256_cvtph_ps,
        _mm256_extractf128_ps, _mm256_fmadd_ps, _mm256_loadu_ps, _mm256_setzero_ps,
    };

    debug_assert_eq!(blob.len(), q.len() * 2);
    let n = q.len();
    let mut i = 0usize;
    let b_ptr = blob.as_ptr();
    let q_ptr = q.as_ptr();
    let mut a0 = _mm256_setzero_ps();
    let mut a1 = _mm256_setzero_ps();
    let mut a2 = _mm256_setzero_ps();
    let mut a3 = _mm256_setzero_ps();
    while i + 32 <= n {
        // SAFETY: `i + 32 <= n` guarantees `blob` has `(i + 32) * 2` bytes and
        // `q` has `i + 32` floats; `_mm_loadu_si128` and `_mm256_loadu_ps`
        // accept 1-byte alignment.
        unsafe {
            let b0 = _mm256_cvtph_ps(_mm_loadu_si128(b_ptr.add(i * 2).cast::<__m128i>()));
            let b1 = _mm256_cvtph_ps(_mm_loadu_si128(b_ptr.add((i + 8) * 2).cast::<__m128i>()));
            let b2 = _mm256_cvtph_ps(_mm_loadu_si128(b_ptr.add((i + 16) * 2).cast::<__m128i>()));
            let b3 = _mm256_cvtph_ps(_mm_loadu_si128(b_ptr.add((i + 24) * 2).cast::<__m128i>()));
            a0 = _mm256_fmadd_ps(b0, _mm256_loadu_ps(q_ptr.add(i)), a0);
            a1 = _mm256_fmadd_ps(b1, _mm256_loadu_ps(q_ptr.add(i + 8)), a1);
            a2 = _mm256_fmadd_ps(b2, _mm256_loadu_ps(q_ptr.add(i + 16)), a2);
            a3 = _mm256_fmadd_ps(b3, _mm256_loadu_ps(q_ptr.add(i + 24)), a3);
        }
        i += 32;
    }
    while i + 8 <= n {
        unsafe {
            let b0 = _mm256_cvtph_ps(_mm_loadu_si128(b_ptr.add(i * 2).cast::<__m128i>()));
            a0 = _mm256_fmadd_ps(b0, _mm256_loadu_ps(q_ptr.add(i)), a0);
        }
        i += 8;
    }
    let acc = _mm256_add_ps(_mm256_add_ps(a0, a1), _mm256_add_ps(a2, a3));
    let lo = _mm256_castps256_ps128(acc);
    let hi = _mm256_extractf128_ps::<1>(acc);
    let sum4 = _mm_add_ps(lo, hi);
    let sum2 = _mm_add_ps(sum4, _mm_movehl_ps(sum4, sum4));
    let sum1 = _mm_add_ss(sum2, _mm_shuffle_ps::<1>(sum2, sum2));
    let mut sum = _mm_cvtss_f32(sum1);
    let (chunks, _) = blob.as_chunks::<2>();
    while i < n {
        sum += f16_to_f32(u16::from_le_bytes(chunks[i])) * q[i];
        i += 1;
    }
    sum
}

#[allow(dead_code)]
fn dot_blob_f16_scalar(blob: &[u8], q: &[f32]) -> f32 {
    let (chunks, _) = blob.as_chunks::<2>();
    let mut acc = [0.0f32; 8];
    let n8 = (q.len() / 8) * 8;
    let mut i = 0;
    while i < n8 {
        for lane in 0..8 {
            acc[lane] += f16_to_f32(u16::from_le_bytes(chunks[i + lane])) * q[i + lane];
        }
        i += 8;
    }
    let mut sum = ((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7]));
    while i < q.len() {
        sum += f16_to_f32(u16::from_le_bytes(chunks[i])) * q[i];
        i += 1;
    }
    sum
}

/// Legacy v1 `f32` dot product (read-only v1 caches and mid-migration reads).
fn dot_blob_f32_scalar(blob: &[u8], q: &[f32]) -> f32 {
    let (chunks, _) = blob.as_chunks::<4>();
    let mut acc = [0.0f32; 8];
    let n8 = (q.len() / 8) * 8;
    let mut i = 0;
    while i < n8 {
        for lane in 0..8 {
            acc[lane] += f32::from_le_bytes(chunks[i + lane]) * q[i + lane];
        }
        i += 8;
    }
    let mut sum = ((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7]));
    while i < q.len() {
        sum += f32::from_le_bytes(chunks[i]) * q[i];
        i += 1;
    }
    sum
}

/// `file:` URI of `path` opened read-only, for `ATTACH`.
pub(super) fn readonly_uri(path: &Path) -> String {
    let mut uri = String::from("file:");
    for &b in path.as_os_str().as_encoded_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            uri.push(char::from(b));
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri.push_str("?mode=ro");
    uri
}

fn meta_get(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
        .optional()
}

type CompactState = (Option<String>, Option<String>, i64);

fn read_compact_state(conn: &Connection) -> rusqlite::Result<Option<CompactState>> {
    let version = meta_get(conn, "schema_version")?;
    if version.as_deref().and_then(|v| v.parse::<u32>().ok()) != Some(CACHE_SCHEMA_VERSION) {
        return Ok(None);
    }
    if meta_get(conn, F32_MIGRATION_KEY)?.as_deref() != Some(F32_MIGRATION_COMPACT) {
        return Ok(None);
    }
    let instance = meta_get(conn, "instance")?;
    let revision = meta_get(conn, "revision")?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    Ok(Some((instance, revision, page_size)))
}

enum CompactProbe {
    Ready(Connection, CompactState),
    NotNeeded,
    Deferred,
}

/// Opens `path` read-only (without `SQLITE_OPEN_URI` so `VACUUM INTO ?1` treats
/// destinations strictly as literal OS paths) and reads compact state if present.
fn open_compact_state(path: &Path, busy_timeout: Duration) -> Result<CompactProbe> {
    if !path.is_file() {
        return Ok(CompactProbe::NotNeeded);
    }
    let classify = |e: rusqlite::Error| -> Result<CompactProbe> {
        if is_readonly_recovery(&e) || is_busy_error(&e) {
            Ok(CompactProbe::Deferred)
        } else if is_ignorable_readonly_error(&e) {
            Ok(CompactProbe::NotNeeded)
        } else {
            Err(db(e))
        }
    };
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = match Connection::open_with_flags(path, flags) {
        Ok(conn) => conn,
        Err(e) => return classify(e),
    };
    conn.busy_timeout(busy_timeout).map_err(db)?;
    match read_compact_state(&conn) {
        Ok(Some(state)) => Ok(CompactProbe::Ready(conn, state)),
        Ok(None) => Ok(CompactProbe::NotNeeded),
        Err(e) => classify(e),
    }
}

fn clear_f32_migration(
    path: &Path,
    busy_timeout: Duration,
    sync_off: bool,
) -> rusqlite::Result<()> {
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(busy_timeout)?;
    if sync_off {
        conn.execute_batch("PRAGMA synchronous = OFF")?;
    }
    let t = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    t.execute("DELETE FROM meta WHERE key = ?1", [F32_MIGRATION_KEY])?;
    t.commit()
}

fn is_readonly_recovery(e: &rusqlite::Error) -> bool {
    e.sqlite_error().is_some_and(|se| {
        matches!(
            se.extended_code,
            rusqlite::ffi::SQLITE_READONLY_ROLLBACK | rusqlite::ffi::SQLITE_READONLY_RECOVERY
        )
    })
}

fn is_ignorable_readonly_error(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(
            ErrorCode::NotADatabase
                | ErrorCode::DatabaseCorrupt
                | ErrorCode::CannotOpen
                | ErrorCode::Unknown
        )
    )
}

fn is_busy_error(e: &rusqlite::Error) -> bool {
    matches!(
        e.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

#[cfg(any(windows, test))]
fn is_windows_rename_busy_code(e: &std::io::Error) -> bool {
    // On Windows, `MoveFileExW` replacing a file still held by a SQLite reader
    // returns `ERROR_ACCESS_DENIED` (5) or `ERROR_SHARING_VIOLATION` (32).
    matches!(e.raw_os_error(), Some(5 | 32))
}

/// Whether `fs::rename` over `vectors.sqlite` failed because a Windows reader
/// still holds the file open (`ERROR_ACCESS_DENIED` or `ERROR_SHARING_VIOLATION`).
fn is_windows_rename_busy(e: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        is_windows_rename_busy_code(e)
    }
    #[cfg(not(windows))]
    {
        let _ = e;
        false
    }
}

fn journal_path_for(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push("-journal");
    PathBuf::from(s)
}

/// Private staging file inside `.index/` matching [`crate::fsutil::atomic_temp_target`]
/// so `sweep_orphan_temps` also cleans it after `SIGKILL`.
struct StagedFile {
    path: PathBuf,
    armed: bool,
}

impl StagedFile {
    fn create_private(dir: &Path, target_name: &str) -> Result<Self> {
        let name = format!(
            ".{target_name}.tmp-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>(),
        );
        let path = dir.join(name);
        let mut options = fs::OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options.open(&path).map_err(|e| Error::io_at(dir, e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if let Err(e) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
                drop(file);
                let _ = fs::remove_file(&path);
                return Err(Error::io_at(&path, e));
            }
        }
        drop(file);
        Ok(Self { path, armed: true })
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
            let _ = fs::remove_file(journal_path_for(&self.path));
        }
    }
}

/// Runs `body` with a SQLite progress callback invoked every `n_ops` VM
/// instructions; returning `true` from `should_abort` interrupts the active
/// statement with `SQLITE_INTERRUPT`. Unconditionally deregisters on exit.
fn with_progress_handler<F, T>(
    conn: &Connection,
    n_ops: i32,
    mut should_abort: F,
    body: impl FnOnce() -> T,
) -> T
where
    F: FnMut() -> bool,
{
    unsafe extern "C" fn trampoline<F: FnMut() -> bool>(ctx: *mut std::ffi::c_void) -> i32 {
        // SAFETY: `ctx` points to `should_abort` for the duration of `body` and
        // `Guard::drop` deregisters it before `should_abort` drops. Catch any
        // panic so unwinding never crosses FFI.
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let f = unsafe { &mut *ctx.cast::<F>() };
            f()
        }));
        match res {
            Ok(true) | Err(_) => 1,
            Ok(false) => 0,
        }
    }
    struct Guard(*mut rusqlite::ffi::sqlite3);
    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: `self.0` is the live handle owned by `conn` for this scope.
            unsafe {
                rusqlite::ffi::sqlite3_progress_handler(self.0, 0, None, std::ptr::null_mut());
            }
        }
    }
    // SAFETY: `conn` is single-threaded (`!Sync`) and outlives `_guard`.
    let raw = unsafe { conn.handle() };
    let ctx = std::ptr::from_mut(&mut should_abort).cast::<std::ffi::c_void>();
    unsafe {
        rusqlite::ffi::sqlite3_progress_handler(raw, n_ops, Some(trampoline::<F>), ctx);
    }
    let _guard = Guard(raw);
    body()
}

fn max_batch_payload_bytes(model: &str, entries: &[(String, Vec<f32>)]) -> usize {
    entries
        .iter()
        .map(|(hash, v)| {
            model
                .len()
                .saturating_add(hash.len())
                .saturating_add(v.len().saturating_mul(2))
        })
        .max()
        .unwrap_or(0)
}

fn fresh_page_size(max_payload_bytes: usize) -> u32 {
    if max_payload_bytes <= WIDE_PAGE_MAX_PAYLOAD_BYTES {
        LARGE_PAGE_SIZE
    } else {
        SMALL_PAGE_SIZE
    }
}

/// Opens an existing non-empty cache without initializing an empty file.
fn open_existing_conn(path: &Path) -> rusqlite::Result<Option<Connection>> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_URI;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    if pages == 0 {
        return Ok(None);
    }
    init_open_conn(conn, pages, 0).map(Some)
}

/// Opens the cache database (creating when `create` is true) and brings its
/// layout up to date.
fn open_conn(path: &Path, create: bool, max_payload_bytes: usize) -> rusqlite::Result<Connection> {
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_URI;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let conn = Connection::open_with_flags(path, flags)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    init_open_conn(conn, pages, max_payload_bytes)
}

fn init_open_conn(
    mut conn: Connection,
    pages: i64,
    max_payload_bytes: usize,
) -> rusqlite::Result<Connection> {
    if pages == 0 {
        // `vectors` is a WITHOUT ROWID table (index B-tree), so SQLite's inline
        // cell limit is `(page_size - 12) * 64 / 255 - 23`: 1,002 B at 4 KiB
        // and 8,197 B at 32 KiB. Typical models (<= 3,072-d f16) stay inline
        // at 32 KiB with zero overflow; wider rows (e.g. 4,096-d f16 = 8,192 B
        // + keys) would spill a full 32 KiB overflow page each, so pick 4 KiB.
        let page_size = fresh_page_size(max_payload_bytes);
        conn.execute_batch(&format!("PRAGMA page_size = {page_size};"))?;
    }
    conn.execute_batch("PRAGMA cache_size = -65536; PRAGMA temp_store = MEMORY;")?;
    #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
    conn.execute_batch("PRAGMA synchronous = OFF")?;
    // Fast path: when the cache is already initialised at the current schema
    // version with an identity and rollback journal, avoid starting a write
    // transaction (and its fsync) on every open.
    let expected_version = CACHE_SCHEMA_VERSION.to_string();
    let ready = (|| -> rusqlite::Result<bool> {
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Ok(false);
        }
        let tables: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name IN ('meta', 'vectors')",
            [],
            |r| r.get(0),
        )?;
        if tables != 2 {
            return Ok(false);
        }
        if meta_get(&conn, "schema_version")?.as_deref() != Some(expected_version.as_str()) {
            return Ok(false);
        }
        let has_instance: i64 = conn.query_row(
            "SELECT count(*) FROM meta WHERE key = 'instance'",
            [],
            |r| r.get(0),
        )?;
        let has_text_index: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'vectors_text'",
            [],
            |r| r.get(0),
        )?;
        Ok(has_instance > 0 && has_text_index == 1)
    })()?;
    if ready {
        return Ok(conn);
    }
    conn.query_row("PRAGMA journal_mode = DELETE", [], |r| {
        r.get::<_, String>(0)
    })?;
    let t = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    t.execute_batch(DDL)?;
    let version = meta_get(&t, "schema_version")?;
    let legacy_version = LEGACY_F32_SCHEMA_VERSION.to_string();
    if version.as_deref() == Some(legacy_version.as_str()) {
        // In-place v1→v2 upgrade: preserve every existing `f32` row and keep
        // `instance`/`revision` intact (search scores are unchanged until
        // batches convert rows). Bumping `schema_version` to 2 right away
        // guarantees v0.6.0 refuses to misread any newly inserted `f16` row.
        t.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('schema_version', ?1)",
            [expected_version],
        )?;
        let has_rows: bool =
            t.query_row("SELECT EXISTS(SELECT 1 FROM vectors)", [], |r| r.get(0))?;
        if has_rows {
            t.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                [F32_MIGRATION_KEY, F32_MIGRATION_ROWS],
            )?;
        } else {
            t.execute("DELETE FROM meta WHERE key = ?1", [F32_MIGRATION_KEY])?;
        }
    } else if version.as_deref() != Some(expected_version.as_str()) {
        t.execute_batch("DROP TABLE vectors")?;
        t.execute_batch(DDL)?;
        t.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('schema_version', ?1)",
            [expected_version],
        )?;
        t.execute(
            "DELETE FROM meta WHERE key IN ('instance', 'revision', ?1)",
            [F32_MIGRATION_KEY],
        )?;
    }
    t.execute(
        "INSERT OR IGNORE INTO meta(key, value) VALUES ('instance', ?1)",
        [format!("{:032x}", rand::random::<u128>())],
    )?;
    t.commit()?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Library;

    #[test]
    fn insert_present_and_get() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut cache = VectorCache::open(lib.root()).unwrap();
        lib.write(|tx| {
            cache.insert(
                tx,
                "m",
                &[("a".into(), vec![3.0, 4.0]), ("b".into(), vec![1.0, 0.0])],
            )?;
            cache.insert(tx, "other", &[("a".into(), vec![0.0, 2.0])])
        })
        .unwrap();
        let present = cache.present("m", ["a", "c"]).unwrap();
        assert_eq!(present, HashSet::from(["a".to_owned()]));
        let got = cache.get("m", "a").unwrap().expect("vector present");
        assert_eq!(got.len(), 2);
        assert!((got[0] - 0.6).abs() < 5e-4, "got {}", got[0]);
        assert!((got[1] - 0.8).abs() < 5e-4, "got {}", got[1]);
        assert_eq!(cache.count(None).unwrap(), 3);

        let err = lib
            .write(|tx| cache.insert(tx, "m", &[("x".into(), vec![f32::NAN])]))
            .unwrap_err();
        assert_eq!(err.code(), "inference");
        // The failed batch left nothing behind.
        assert_eq!(cache.count(Some("m")).unwrap(), 2);
        drop(cache);
        // Survives reopening.
        assert_eq!(
            VectorCache::open(lib.root()).unwrap().count(None).unwrap(),
            3
        );
    }

    #[test]
    fn uri_escapes_special_characters() {
        assert_eq!(
            readonly_uri(Path::new("/a b/c?#%.sqlite")),
            "file:/a%20b/c%3F%23%25.sqlite?mode=ro"
        );
    }

    #[cfg(unix)]
    #[test]
    fn readonly_uri_preserves_non_utf8_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let path = Path::new(OsStr::from_bytes(b"/a/\xff/idx.sqlite"));
        assert_eq!(readonly_uri(path), "file:/a/%FF/idx.sqlite?mode=ro");
    }

    #[test]
    fn prune_against_index_removes_unreferenced_without_buffering_hashes() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut meeting = crate::schema::Meeting::new(
            crate::MeetingId::parse("m-000001").unwrap(),
            crate::schema::Source::Recording,
            crate::schema::now(),
        );
        meeting.segments.push(crate::schema::Segment {
            id: 1,
            track: "system".into(),
            speaker: None,
            start: 0.0,
            end: 2.0,
            text: "Hello world from synthetic test".into(),
            original_text: None,
            words: vec![],
            speech_overlap: vec![],
        });
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        lib.write(|tx| crate::index::Index::rebuild(tx)).unwrap();
        let mut idx = crate::index::Index::open(lib.root()).unwrap();
        let kept_hash = idx
            .pending_windows("m", None)
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .text_sha256;

        let mut cache = VectorCache::open(lib.root()).unwrap();
        lib.write(|tx| {
            cache.insert(
                tx,
                "m",
                &[
                    (kept_hash.clone(), vec![1.0, 0.0]),
                    ("stale-hash-1".into(), vec![0.0, 1.0]),
                ],
            )?;
            cache.insert(tx, "other", &[("stale-hash-2".into(), vec![0.0, 1.0])])
        })
        .unwrap();

        let removed = lib.write(|tx| idx.prune_vectors(tx)).unwrap();
        assert_eq!(removed, 2);
        assert_eq!(cache.count(None).unwrap(), 1);
        assert!(cache.get("m", &kept_hash).unwrap().is_some());
        assert!(cache.get("m", "stale-hash-1").unwrap().is_none());
        assert!(cache.get("other", "stale-hash-2").unwrap().is_none());
    }

    #[test]
    fn prune_against_index_refuses_missing_index_without_creating_it() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut cache = VectorCache::open(lib.root()).unwrap();
        let missing = tmp.path().join("does-not-exist.sqlite");
        let err = lib
            .write(|tx| cache.prune_against_index(tx, &missing))
            .unwrap_err();
        assert_eq!(err.code(), "not_found");
        assert!(!missing.exists());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_library_path_prunes_via_attach() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let tmp = tempfile::tempdir().unwrap();
        // A missing non-UTF-8 path reaches the file check rather than being
        // rejected as non-UTF-8.
        let lib_utf8 = Library::open(tmp.path().join("utf8")).unwrap();
        let mut cache = VectorCache::open(lib_utf8.root()).unwrap();
        let bad = tmp.path().join(OsStr::from_bytes(b"idx-\xff.sqlite"));
        let err = lib_utf8
            .write(|tx| cache.prune_against_index(tx, &bad))
            .unwrap_err();
        assert_eq!(err.code(), "not_found");

        // On Unix filesystems that allow non-UTF-8 paths (e.g. Linux ext4/tmpfs),
        // also exercise direct ATTACH pruning, Index::rebuild, and prune_vectors.
        let non_utf8_root = tmp.path().join(OsStr::from_bytes(b"lib-\xff"));
        match fs::create_dir(&non_utf8_root) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(libc::EILSEQ) => return,
            Err(e) => panic!("unexpected create_dir error: {e}"),
        }
        let lib = Library::open(&non_utf8_root).unwrap();
        let mut meeting = crate::schema::Meeting::new(
            crate::MeetingId::parse("m-000001").unwrap(),
            crate::schema::Source::Recording,
            crate::schema::now(),
        );
        meeting.segments.push(crate::schema::Segment {
            id: 1,
            track: "system".into(),
            speaker: None,
            start: 0.0,
            end: 2.0,
            text: "Hello from non-UTF-8 library".into(),
            original_text: None,
            words: vec![],
            speech_overlap: vec![],
        });
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        lib.write(|tx| crate::index::Index::rebuild(tx)).unwrap();
        let mut idx = crate::index::Index::open(lib.root()).unwrap();
        let kept_hash = idx
            .pending_windows("m", None)
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .text_sha256;
        let mut cache = VectorCache::open(lib.root()).unwrap();
        lib.write(|tx| {
            cache.insert(
                tx,
                "m",
                &[
                    (kept_hash.clone(), vec![1.0, 0.0]),
                    ("stale-non-utf8".into(), vec![0.0, 1.0]),
                ],
            )
        })
        .unwrap();
        let report = lib.write(|tx| crate::index::Index::rebuild(tx)).unwrap();
        assert_eq!(report.vectors_pruned, 1);
        assert_eq!(cache.count(None).unwrap(), 1);
        lib.write(|tx| {
            idx.remove_meeting(tx, &meeting.id)?;
            idx.prune_vectors(tx)
        })
        .unwrap();
        assert_eq!(cache.count(None).unwrap(), 0);
    }

    #[test]
    fn extreme_finite_vectors_keep_their_direction_after_storage() {
        for x in [1e30, 1e-30, f32::MAX, f32::from_bits(1)] {
            let mut v = [x, 0.0];
            normalize(&mut v);
            assert_eq!(dot_blob(&encode_vector(&v), &[1.0, 0.0]), Some(1.0));
        }
        let mut v = [f32::MAX; 2];
        normalize(&mut v);
        assert_eq!(v, [std::f32::consts::FRAC_1_SQRT_2; 2]);
    }

    #[test]
    fn f16_ieee754_exact_and_roundtrip() {
        // Special and exact values.
        assert_eq!(f32_to_f16(0.0), 0x0000);
        assert_eq!(f32_to_f16(-0.0), 0x8000);
        assert_eq!(f32_to_f16(1.0), 0x3C00);
        assert_eq!(f32_to_f16(-1.0), 0xBC00);
        assert_eq!(f32_to_f16(0.5), 0x3800);
        assert_eq!(f32_to_f16(65504.0), 0x7BFF);
        assert_eq!(f32_to_f16(-65504.0), 0xFBFF);
        // Overflow & ties-to-even at max finite boundary (65520.0 ties to +inf).
        assert_eq!(f32_to_f16(65519.996), 0x7BFF);
        assert_eq!(f32_to_f16(65520.0), 0x7C00);
        assert_eq!(f32_to_f16(-65520.0), 0xFC00);
        assert_eq!(f32_to_f16(f32::INFINITY), 0x7C00);
        assert_eq!(f32_to_f16(f32::NEG_INFINITY), 0xFC00);
        assert_ne!(f32_to_f16(f32::NAN) & 0x03FF, 0);
        assert_eq!(f32_to_f16(f32::NAN) & 0x7C00, 0x7C00);
        // Subnormals and ties-to-even at subnormal/zero and subnormal/normal boundaries.
        assert_eq!(f32_to_f16(2.0f32.powi(-25)), 0x0000); // exact tie -> even 0
        assert_eq!(f32_to_f16(f32::from_bits(0x3300_0001)), 0x0001); // > 2^-25 -> 2^-24
        assert_eq!(f32_to_f16(2.0f32.powi(-24)), 0x0001);
        assert_eq!(f32_to_f16(1.5 * 2.0f32.powi(-24)), 0x0002); // tie -> even 2
        assert_eq!(f32_to_f16(f32::from_bits(0x387F_A000)), 0x03FE); // 1022.5 * 2^-24 -> even
        assert_eq!(f32_to_f16(f32::from_bits(0x387F_A001)), 0x03FF);
        assert_eq!(f32_to_f16(f32::from_bits(0x387F_DFFF)), 0x03FF);
        assert_eq!(f32_to_f16(f32::from_bits(0x387F_E000)), 0x0400); // 1023.5 * 2^-24 -> 2^-14

        // Exhaustive check across all 65,536 binary16 patterns.
        for h in 0u16..=u16::MAX {
            let f = f16_to_f32(h);
            let exp = (h >> 10) & 0x1F;
            let mant = h & 0x03FF;
            if exp == 0x1F && mant != 0 {
                assert!(f.is_nan(), "h={h:#06x}");
                let back = f32_to_f16(f);
                assert!((back & 0x7C00) == 0x7C00 && (back & 0x03FF) != 0);
            } else {
                let sign = if (h & 0x8000) != 0 { -1.0f64 } else { 1.0f64 };
                let expected = match exp {
                    0 => sign * f64::from(mant) * 2.0f64.powi(-24),
                    0x1F => sign * f64::INFINITY,
                    _ => sign * (1.0 + f64::from(mant) / 1024.0) * 2.0f64.powi(i32::from(exp) - 15),
                };
                assert_eq!(f.to_bits(), (expected as f32).to_bits(), "h={h:#06x}");
                assert_eq!(f32_to_f16(f), h, "round-trip failed for h={h:#06x}");
            }
        }

        // Unit vectors keep per-element error well below 5e-4.
        for dim in [384usize, 1024] {
            let mut v: Vec<f32> = (0..dim).map(|i| ((i as f32) * 0.37).sin()).collect();
            normalize(&mut v);
            let max_err = v
                .iter()
                .map(|&x| (f16_to_f32(f32_to_f16(x)) - x).abs())
                .fold(0.0f32, f32::max);
            assert!(max_err < 5e-4, "dim={dim} max_err={max_err}");
        }
    }

    #[test]
    fn dot_blob_simd_matches_reference_across_dims_and_unaligned_offsets() {
        for dim in [0usize, 1, 3, 7, 15, 16, 17, 31, 32, 33, 384, 768, 1024] {
            let mut a: Vec<f32> = (0..dim)
                .map(|i| ((i as f32 * 0.37).sin()) * 0.5 - ((i as f32 * 0.13).cos()) * 0.25)
                .collect();
            let mut b: Vec<f32> = (0..dim)
                .map(|i| ((i as f32 * 0.29).cos()) * 0.4 + ((i as f32 * 0.19).sin()) * 0.3)
                .collect();
            normalize(&mut a);
            normalize(&mut b);
            let expected_f32: f64 = a
                .iter()
                .zip(&b)
                .map(|(&x, &y)| f64::from(x) * f64::from(y))
                .sum();
            let expected_f16: f64 = a
                .iter()
                .zip(&b)
                .map(|(&x, &y)| f64::from(f16_to_f32(f32_to_f16(x))) * f64::from(y))
                .sum();

            let raw_f16 = encode_vector(&a);
            let raw_f32 = encode_f32_vector(&a);
            assert_eq!(raw_f16.len(), dim * 2);
            assert_eq!(raw_f32.len(), dim * 4);
            for pad in 0..4 {
                let mut padded_f16 = vec![0xAAu8; pad];
                padded_f16.extend_from_slice(&raw_f16);
                let slice_f16 = &padded_f16[pad..];
                let got = dot_blob(slice_f16, &b).expect("matching f16 len");
                let got_scalar = dot_blob_f16_scalar(slice_f16, &b);
                assert!(
                    (f64::from(got) - expected_f16).abs() < 1e-5,
                    "f16 dim={dim} pad={pad}: got {got} vs {expected_f16}"
                );
                assert!(
                    (got - got_scalar).abs() < 1e-5,
                    "f16 scalar mismatch dim={dim} pad={pad}: {got} vs {got_scalar}"
                );
                assert!(
                    (f64::from(got) - expected_f32).abs() < 5e-4,
                    "f16 vs f32 dim={dim} pad={pad}: got {got} vs {expected_f32}"
                );

                let mut padded_f32 = vec![0x55u8; pad];
                padded_f32.extend_from_slice(&raw_f32);
                let got_legacy = dot_blob(&padded_f32[pad..], &b).expect("matching f32 len");
                assert!(
                    (f64::from(got_legacy) - expected_f32).abs() < 1e-4,
                    "legacy f32 dim={dim} pad={pad}: got {got_legacy} vs {expected_f32}"
                );
            }
            assert_eq!(dot_blob(&raw_f16, &vec![0.0; dim + 1]), None);
            if dim != 1 {
                // Note: for dim=1, 4 bytes equals both 1*f32 and 2*f16; search.rs
                // prevents cross-dim aliasing by filtering on `vectors.dim = ?`.
                assert_eq!(dot_blob(&raw_f32, &vec![0.0; dim + 1]), None);
            }
            if dim > 0 {
                assert_eq!(dot_blob(&raw_f16[..raw_f16.len() - 1], &b), None);
            }
        }
    }

    #[test]
    fn open_upgrades_legacy_cache_with_vectors_text_index() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut cache = VectorCache::open(lib.root()).unwrap();
        lib.write(|tx| cache.insert(tx, "m", &[("h1".into(), vec![1.0, 0.0])]))
            .unwrap();
        drop(cache);
        // Drop the covering index to simulate a pre-upgrade cache.
        let conn = Connection::open(VectorCache::path(lib.root())).unwrap();
        conn.execute("DROP INDEX vectors_text", []).unwrap();
        drop(conn);
        let reopened = VectorCache::open(lib.root()).unwrap();
        assert_eq!(reopened.get("m", "h1").unwrap(), Some(vec![1.0, 0.0]));
        let has_idx: i64 = reopened
            .conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'vectors_text'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_idx, 1);
    }

    #[test]
    fn open_upgrades_large_legacy_cache_without_vacuuming_page_size() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let path = VectorCache::path(lib.root());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Construct a legacy 4 KiB-page cache (> 4096 pages, > 16 MiB) that
        // already has schema_version = 1 + instance, but lacks `vectors_text`.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA page_size = 4096;
             PRAGMA journal_mode = DELETE;
             PRAGMA synchronous = OFF;
             CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE vectors (
                 model TEXT NOT NULL,
                 text_sha256 TEXT NOT NULL,
                 dim INTEGER NOT NULL,
                 vector BLOB NOT NULL,
                 PRIMARY KEY (model, text_sha256)
             ) WITHOUT ROWID;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO meta(key, value) VALUES ('schema_version', ?1), ('instance', 'legacy-1')",
            [LEGACY_F32_SCHEMA_VERSION.to_string()],
        )
        .unwrap();
        let blob = encode_f32_vector(&vec![0.5f32; 1024]);
        conn.execute_batch("BEGIN IMMEDIATE").unwrap();
        {
            let mut stmt = conn
                .prepare("INSERT INTO vectors(model, text_sha256, dim, vector) VALUES ('m', ?1, 1024, ?2)")
                .unwrap();
            for i in 0..4_200usize {
                stmt.execute(rusqlite::params![format!("h-{i:05}"), &blob])
                    .unwrap();
            }
        }
        conn.execute_batch("COMMIT").unwrap();
        let pages_before: i64 = conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        let page_size_before: i64 = conn
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap();
        assert!(
            pages_before > 4096,
            "expected >4096 pages, got {pages_before}"
        );
        assert_eq!(page_size_before, 4096);
        drop(conn);

        let reopened = VectorCache::open(lib.root()).unwrap();
        let has_idx: i64 = reopened
            .conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'vectors_text'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let page_size_after: i64 = reopened
            .conn
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap();
        assert_eq!(has_idx, 1, "vectors_text index must be created");
        assert_eq!(
            page_size_after, 4096,
            "large legacy cache (> 4096 pages) must not trigger an unbounded VACUUM"
        );
        assert_eq!(reopened.count(None).unwrap(), 4_200);
        assert!(VectorCache::needs_f32_conversion(lib.root()).unwrap());
    }

    #[test]
    fn v1_f32_cache_upgrades_in_batches_with_live_search_and_shrinks() {
        use crate::index::{CursorRequest, Index, QueryVector, SearchMode, SearchQuery};

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let texts = [
            "Quarterly budget approved for spring launch.",
            "Engineering roadmap review for storage engine.",
            "Holiday venue booking and catering plans.",
            "Security audit findings and remediation steps.",
            "Customer onboarding feedback from Lisbon team.",
        ];
        for (i, text) in texts.iter().enumerate() {
            let mut m = crate::schema::Meeting::new(
                crate::MeetingId::parse(&format!("m-00000{}", i + 1)).unwrap(),
                crate::schema::Source::Import,
                crate::schema::now(),
            );
            m.segments.push(crate::schema::Segment {
                id: 1,
                track: "system".into(),
                speaker: None,
                start: 0.0,
                end: 3.0,
                text: (*text).into(),
                original_text: None,
                words: vec![],
                speech_overlap: vec![],
            });
            lib.write(|tx| {
                tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)
            })
            .unwrap();
        }
        lib.write(|tx| Index::rebuild(tx)).unwrap();

        let pending = Index::open_readonly(lib.root())
            .unwrap()
            .pending_windows("m", None)
            .unwrap();
        assert_eq!(pending.len(), 5);

        let dim = 1024usize;
        let basis = |slot: usize| {
            let mut v = vec![0.0f32; dim];
            v[slot % dim] = 1.0;
            v[(slot + 7) % dim] = 0.25;
            v
        };
        let mut entries: Vec<(String, String, Vec<f32>)> = pending
            .iter()
            .enumerate()
            .map(|(i, w)| ("m".to_owned(), w.text_sha256.clone(), basis(i)))
            .collect();
        // Add extra v1 rows sorting AFTER "m" so batch 1 converts 2 of "m"'s 5
        // rows, leaving genuine mixed f16 + f32 rows inside the queried model.
        for i in 0..35usize {
            entries.push(("z-extra".to_owned(), format!("pad-{i:04}"), basis(100 + i)));
        }
        let borrowed: Vec<(&str, &str, Vec<f32>)> = entries
            .iter()
            .map(|(m, h, v)| (m.as_str(), h.as_str(), v.clone()))
            .collect();
        VectorCache::seed_v1_f32_for_test(lib.root(), &borrowed);
        let size_before = fs::metadata(VectorCache::path(lib.root())).unwrap().len();
        assert!(VectorCache::needs_f32_conversion(lib.root()).unwrap());
        assert!(!VectorCache::needs_compaction(lib.root()).unwrap());

        let q = SearchQuery {
            text: Some("budget".into()),
            mode: SearchMode::Semantic,
            query_vector: Some(QueryVector {
                model: "m".into(),
                vector: basis(0),
            }),
            ..SearchQuery::default()
        };
        let collect_pages = |idx: &Index| -> Vec<crate::MeetingId> {
            let mut ids = Vec::new();
            let mut req = CursorRequest::first(2);
            loop {
                let page = idx.search_page(&q, &req).unwrap();
                ids.extend(page.items.into_iter().map(|h| h.meeting_id));
                match page.next_cursor {
                    Some(c) => req = CursorRequest::after(c, 2),
                    None => break,
                }
            }
            ids
        };

        // 1. Read-only search answers BEFORE any write touches v1 vectors.sqlite.
        let ro = Index::open_readonly(lib.root()).unwrap();
        assert!(ro.vectors_attached());
        let before_hits = ro.search(&q).unwrap();
        assert_eq!(before_hits.len(), 5);
        assert_eq!(before_hits[0].meeting_id, pending[0].meeting_id);
        let before_paged = collect_pages(&ro);
        assert_eq!(
            before_paged,
            before_hits
                .iter()
                .map(|h| h.meeting_id.clone())
                .collect::<Vec<_>>()
        );
        let pre_open_cursor = ro
            .search_page(&q, &CursorRequest::first(2))
            .unwrap()
            .next_cursor
            .unwrap();
        drop(ro);

        // 2. Opening VectorCache upgrades schema_version to "2" (v0.6.0-safe)
        //    without dropping rows or invalidating existing cursors.
        let mut cache = VectorCache::open(lib.root()).unwrap();
        assert_eq!(
            meta_get(&cache.conn, "schema_version").unwrap().as_deref(),
            Some("2")
        );
        assert_eq!(cache.count(None).unwrap(), 40);
        Index::open_readonly(lib.root())
            .unwrap()
            .search_page(&q, &CursorRequest::after(pre_open_cursor, 2))
            .unwrap();

        // Verify the cursor-based batch query uses a PRIMARY KEY seek, not a full scan.
        let plan: String = cache
            .conn
            .query_row(
                "EXPLAIN QUERY PLAN
                 SELECT model, text_sha256, dim, vector FROM vectors
                 WHERE (model, text_sha256) > ('m', '0000')
                   AND dim > 0 AND length(vector) = dim * 4
                 ORDER BY model, text_sha256 LIMIT 3",
                [],
                |r| r.get(3),
            )
            .unwrap();
        assert!(
            plan.contains("SEARCH vectors USING PRIMARY KEY"),
            "expected PRIMARY KEY seek, got: {plan}"
        );

        // 3. Partial batch conversion (limit = 2) converts 2 of "m"'s 5 rows,
        //    leaving genuine mixed f16 + f32 rows inside "m" searchable via both
        //    `search` and `search_page`.
        let mid_cursor = Index::open_readonly(lib.root())
            .unwrap()
            .search_page(&q, &CursorRequest::first(2))
            .unwrap()
            .next_cursor
            .unwrap();
        let mut pk_cursor = None;
        let (converted_1, has_more_1) = lib
            .write(|tx| cache.convert_f32_batch(tx, 2, &mut pk_cursor))
            .unwrap();
        assert_eq!(converted_1, 2);
        assert!(has_more_1);
        assert!(pk_cursor.is_some());
        let (m_f16, m_f32): (i64, i64) = cache
            .conn
            .query_row(
                "SELECT
                    sum(CASE WHEN length(vector) = dim * 2 THEN 1 ELSE 0 END),
                    sum(CASE WHEN length(vector) = dim * 4 THEN 1 ELSE 0 END)
                 FROM vectors WHERE model = 'm'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((m_f16, m_f32), (2, 3), "expected mixed f16+f32 rows in 'm'");
        assert!(VectorCache::needs_f32_conversion(lib.root()).unwrap());
        let stale_err = Index::open_readonly(lib.root())
            .unwrap()
            .search_page(&q, &CursorRequest::after(mid_cursor, 2))
            .unwrap_err();
        assert_eq!(stale_err.code(), crate::index::CURSOR_STALE);
        let ro_mid = Index::open_readonly(lib.root()).unwrap();
        let mid_hits = ro_mid.search(&q).unwrap();
        assert_eq!(mid_hits.len(), 5);
        assert_eq!(mid_hits[0].meeting_id, pending[0].meeting_id);
        assert_eq!(collect_pages(&ro_mid), before_paged);
        drop(ro_mid);

        // 4. Simulated failure (e.g. disk full / crash mid-batch) rolls back cleanly
        //    without corrupting converted or unconverted rows, and resumes on reopen.
        cache
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_convert BEFORE UPDATE ON vectors
                 BEGIN SELECT RAISE(ABORT, 'simulated disk full'); END;",
            )
            .unwrap();
        assert!(
            lib.write(|tx| cache.convert_f32_batch(tx, 2, &mut pk_cursor))
                .is_err()
        );
        cache
            .conn
            .execute_batch("DROP TRIGGER fail_convert;")
            .unwrap();
        drop(cache);
        let after_fail_hits = Index::open_readonly(lib.root())
            .unwrap()
            .search(&q)
            .unwrap();
        assert_eq!(after_fail_hits.len(), 5);
        assert_eq!(after_fail_hits[0].meeting_id, pending[0].meeting_id);

        // Resume across turns until all rows are f16; conversion marks compact
        // without running VACUUM yet.
        let rest = VectorCache::convert_f32_in_turns(&lib, None, &mut pk_cursor, || false).unwrap();
        assert_eq!(rest, 38);
        assert!(pk_cursor.is_none());
        assert!(!VectorCache::needs_f32_conversion(lib.root()).unwrap());
        assert!(VectorCache::needs_compaction(lib.root()).unwrap());

        let mut cache = VectorCache::open(lib.root()).unwrap();
        assert_eq!(cache.count_non_f16().unwrap(), 0);
        // Steady-state no-op convert_f32_batch preserves active cursors.
        let pre_compact_cursor = Index::open_readonly(lib.root())
            .unwrap()
            .search_page(&q, &CursorRequest::first(2))
            .unwrap()
            .next_cursor
            .unwrap();
        assert_eq!(
            lib.write(|tx| cache.convert_f32_batch(tx, 10, &mut pk_cursor))
                .unwrap(),
            (0, false)
        );
        drop(cache);

        // 5. Idle compaction shrinks vectors.sqlite, clears f32_migration, and
        //    preserves active semantic page cursors.
        assert_eq!(
            VectorCache::compact_migrated_cache(&lib, |_| Ok(u64::MAX), &[], || false, || false)
                .unwrap(),
            CompactOutcome::Compacted
        );
        assert!(!VectorCache::needs_compaction(lib.root()).unwrap());
        assert_eq!(
            VectorCache::compact_migrated_cache(&lib, |_| Ok(u64::MAX), &[], || false, || false)
                .unwrap(),
            CompactOutcome::NotNeeded
        );
        let size_after = fs::metadata(VectorCache::path(lib.root())).unwrap().len();
        assert!(
            size_after < size_before,
            "expected vectors.sqlite to shrink: before={size_before} after={size_after}"
        );
        let ro_after = Index::open_readonly(lib.root()).unwrap();
        assert_eq!(collect_pages(&ro_after), before_paged);
        ro_after
            .search_page(&q, &CursorRequest::after(pre_compact_cursor, 2))
            .unwrap();
    }

    #[test]
    fn unknown_future_schema_version_is_ignored_readonly_and_recreated_on_open() {
        use crate::index::Index;

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        lib.write(|tx| Index::rebuild(tx)).unwrap();
        let mut cache = VectorCache::open(lib.root()).unwrap();
        lib.write(|tx| cache.insert(tx, "m", &[("h1".into(), vec![1.0, 0.0])]))
            .unwrap();
        let old_instance = meta_get(&cache.conn, "instance").unwrap();
        cache
            .conn
            .execute(
                "UPDATE meta SET value = '99' WHERE key = 'schema_version'",
                [],
            )
            .unwrap();
        drop(cache);

        // Read-only search refuses unknown future versions instead of misreading blobs.
        assert!(!Index::open_readonly(lib.root()).unwrap().vectors_attached());
        assert!(!VectorCache::needs_f32_conversion(lib.root()).unwrap());

        // Writer open drops and recreates cleanly at schema_version 2.
        let reopened = VectorCache::open(lib.root()).unwrap();
        assert_eq!(
            meta_get(&reopened.conn, "schema_version")
                .unwrap()
                .as_deref(),
            Some("2")
        );
        assert_eq!(reopened.count(None).unwrap(), 0);
        assert_ne!(meta_get(&reopened.conn, "instance").unwrap(), old_instance);
    }

    #[test]
    fn open_clears_stale_f32_migration_on_empty_v1_upgrade() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        VectorCache::seed_v1_f32_for_test(lib.root(), &[]);
        {
            let conn = Connection::open(VectorCache::path(lib.root())).unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                [F32_MIGRATION_KEY, F32_MIGRATION_ROWS],
            )
            .unwrap();
        }
        let reopened = VectorCache::open(lib.root()).unwrap();
        assert_eq!(meta_get(&reopened.conn, F32_MIGRATION_KEY).unwrap(), None);
        drop(reopened);
        assert!(!VectorCache::needs_f32_conversion(lib.root()).unwrap());
        assert!(!VectorCache::needs_compaction(lib.root()).unwrap());
    }

    #[test]
    fn semantic_search_does_not_alias_f16_and_f32_across_half_dims() {
        use crate::index::{Index, QueryVector, SearchMode, SearchQuery};

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut m = crate::schema::Meeting::new(
            crate::MeetingId::parse("m-000001").unwrap(),
            crate::schema::Source::Import,
            crate::schema::now(),
        );
        m.segments.push(crate::schema::Segment {
            id: 1,
            track: "system".into(),
            speaker: None,
            start: 0.0,
            end: 2.0,
            text: "Budget discussion for product roadmap.".into(),
            original_text: None,
            words: vec![],
            speech_overlap: vec![],
        });
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)
        })
        .unwrap();
        let hash = Index::open_readonly(lib.root())
            .unwrap()
            .pending_windows("m", None)
            .unwrap()[0]
            .text_sha256
            .clone();

        // Store a 4-d f16 vector (8 bytes); a 2-d query (whose f32 len is also 8 bytes)
        // must NOT match it in either unfiltered or filtered semantic search.
        let mut cache = VectorCache::open(lib.root()).unwrap();
        lib.write(|tx| cache.insert(tx, "m", &[(hash.clone(), vec![1.0, 0.0, 0.0, 0.0])]))
            .unwrap();
        let idx = Index::open_readonly(lib.root()).unwrap();
        let q2 = SearchQuery {
            text: Some("budget".into()),
            mode: SearchMode::Semantic,
            query_vector: Some(QueryVector {
                model: "m".into(),
                vector: vec![1.0, 0.0],
            }),
            ..SearchQuery::default()
        };
        assert!(idx.search(&q2).unwrap().is_empty());
        let mut q2_filtered = q2.clone();
        q2_filtered.meeting = Some(m.id.clone());
        assert!(idx.search(&q2_filtered).unwrap().is_empty());

        // Vice versa: a 2-d legacy f32 vector (8 bytes) must NOT match a 4-d query.
        drop(idx);
        drop(cache);
        VectorCache::seed_v1_f32_for_test(lib.root(), &[("m", &hash, vec![1.0, 0.0])]);
        let idx = Index::open_readonly(lib.root()).unwrap();
        let q4 = SearchQuery {
            text: Some("budget".into()),
            mode: SearchMode::Semantic,
            query_vector: Some(QueryVector {
                model: "m".into(),
                vector: vec![1.0, 0.0, 0.0, 0.0],
            }),
            ..SearchQuery::default()
        };
        assert!(idx.search(&q4).unwrap().is_empty());
        let mut q4_filtered = q4.clone();
        q4_filtered.meeting = Some(m.id);
        assert!(idx.search(&q4_filtered).unwrap().is_empty());
    }

    #[test]
    fn dot_blob_rejects_non_finite_scores() {
        for dim in [1usize, 16, 32] {
            let q = vec![1.0f32; dim];
            for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let mut v = vec![0.25f32; dim];
                v[dim - 1] = bad;
                let f16_blob = encode_vector(&v);
                let f32_blob = encode_f32_vector(&v);
                assert_eq!(dot_blob(&f16_blob, &q), None, "f16 dim={dim} bad={bad}");
                assert_eq!(dot_blob(&f32_blob, &q), None, "f32 dim={dim} bad={bad}");
            }
        }
    }

    fn staged_temps_in(lib_root: &Path) -> Vec<String> {
        let dir = lib_root.join(paths::INDEX_DIR);
        let Ok(entries) = fs::read_dir(&dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.starts_with(".vectors.sqlite.tmp-"))
            .collect()
    }

    fn seed_single_meeting_with_window(lib: &Library) -> (crate::MeetingId, String) {
        use crate::index::Index;

        let mut m = crate::schema::Meeting::new(
            crate::MeetingId::parse("m-000001").unwrap(),
            crate::schema::Source::Import,
            crate::schema::now(),
        );
        m.segments.push(crate::schema::Segment {
            id: 1,
            track: "system".into(),
            speaker: None,
            start: 0.0,
            end: 3.0,
            text: "Quarterly budget approved for Lisbon office.".into(),
            original_text: None,
            words: vec![],
            speech_overlap: vec![],
        });
        lib.write(|tx| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            Index::rebuild(tx)
        })
        .unwrap();
        let hash = Index::open_readonly(lib.root())
            .unwrap()
            .pending_windows("m", None)
            .unwrap()[0]
            .text_sha256
            .clone();
        (m.id, hash)
    }

    #[test]
    fn hot_rollback_journal_recovers_via_maintenance_for_v2_and_mid_migration() {
        use crate::index::{Index, QueryVector, SearchMode, SearchQuery};

        for already_v2 in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let lib = Library::open(tmp.path()).unwrap();
            let (meeting_id, hash) = seed_single_meeting_with_window(&lib);
            let mut vec_unit = vec![0.0f32; 1024];
            vec_unit[0] = 1.0;
            VectorCache::seed_hot_rollback_journal_for_test(
                lib.root(),
                &[("m", &hash, vec_unit.clone())],
                already_v2,
            );

            // Before maintenance: read-only attach fails and direct read hits
            // SQLITE_READONLY_ROLLBACK.
            assert!(!Index::open_readonly(lib.root()).unwrap().vectors_attached());
            let ro = Connection::open_with_flags(
                VectorCache::path(lib.root()),
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .unwrap();
            let err = meta_get(&ro, "schema_version").unwrap_err();
            assert_eq!(
                err.sqlite_error().map(|e| e.extended_code),
                Some(rusqlite::ffi::SQLITE_READONLY_ROLLBACK),
                "already_v2={already_v2}"
            );
            drop(ro);
            assert!(VectorCache::needs_f32_conversion(lib.root()).unwrap());

            let mut cursor = None;
            VectorCache::convert_f32_in_turns(&lib, None, &mut cursor, || false).unwrap();

            assert!(!journal_path_for(&VectorCache::path(lib.root())).exists());
            assert!(!VectorCache::needs_f32_conversion(lib.root()).unwrap());
            let verify = Connection::open(VectorCache::path(lib.root())).unwrap();
            let integrity: String = verify
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .unwrap();
            assert_eq!(integrity, "ok", "already_v2={already_v2}");
            drop(verify);

            let idx = Index::open_readonly(lib.root()).unwrap();
            assert!(idx.vectors_attached(), "already_v2={already_v2}");
            let hits = idx
                .search(&SearchQuery {
                    text: Some("budget".into()),
                    mode: SearchMode::Semantic,
                    query_vector: Some(QueryVector {
                        model: "m".into(),
                        vector: vec_unit,
                    }),
                    ..SearchQuery::default()
                })
                .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].meeting_id, meeting_id);
        }

        // Absent vectors.sqlite must not be created by maintenance.
        let empty = tempfile::tempdir().unwrap();
        let lib = Library::open(empty.path()).unwrap();
        assert_eq!(
            VectorCache::convert_f32_in_turns(&lib, None, &mut None, || false).unwrap(),
            0
        );
        assert!(!VectorCache::path(lib.root()).exists());
    }

    #[test]
    fn compaction_checks_headroom_shrinks_upgrades_page_size_and_preserves_cursors() {
        use crate::index::{CursorRequest, Index, QueryVector, SearchMode, SearchQuery};

        let tmp = tempfile::tempdir().unwrap();
        // Exercise literal OS path handling in VACUUM INTO without SQLITE_OPEN_URI
        // (`?` is illegal in Windows paths, so include it on Unix only).
        #[cfg(unix)]
        let lib_root = tmp.path().join("lib #1?% space");
        #[cfg(not(unix))]
        let lib_root = tmp.path().join("lib #1% space");
        let lib = Library::open(&lib_root).unwrap();
        for i in 0..3usize {
            let mut m = crate::schema::Meeting::new(
                crate::MeetingId::parse(&format!("m-00000{}", i + 1)).unwrap(),
                crate::schema::Source::Import,
                crate::schema::now(),
            );
            m.segments.push(crate::schema::Segment {
                id: 1,
                track: "system".into(),
                speaker: None,
                start: 0.0,
                end: 2.0,
                text: format!("Quarterly topic number {i} for Lisbon."),
                original_text: None,
                words: vec![],
                speech_overlap: vec![],
            });
            lib.write(|tx| {
                tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)
            })
            .unwrap();
        }
        lib.write(|tx| Index::rebuild(tx)).unwrap();
        let pending = Index::open_readonly(lib.root())
            .unwrap()
            .pending_windows("m", None)
            .unwrap();

        // Build a 4 KiB-page v2 cache with freed/half-empty pages waiting for compaction.
        let path = VectorCache::path(lib.root());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "PRAGMA page_size = 4096;
                 PRAGMA journal_mode = DELETE;
                 PRAGMA synchronous = OFF;",
            )
            .unwrap();
            conn.execute_batch(DDL).unwrap();
            conn.execute(
                "INSERT INTO meta(key, value) VALUES
                    ('schema_version', '2'),
                    ('instance', ?1),
                    ('revision', '7'),
                    ('f32_migration', 'compact')",
                ["b".repeat(32)],
            )
            .unwrap();
            let mut stmt = conn
                .prepare("INSERT INTO vectors(model, text_sha256, dim, vector) VALUES (?1, ?2, 1024, ?3)")
                .unwrap();
            let f16_blob = encode_vector(&vec![0.5f32; 1024]);
            let f32_blob = encode_f32_vector(&vec![0.5f32; 1024]);
            for w in &pending {
                stmt.execute(params!["m", &w.text_sha256, &f16_blob])
                    .unwrap();
            }
            for i in 0..100usize {
                stmt.execute(params!["z-pad", format!("p-{i:04}"), &f32_blob])
                    .unwrap();
            }
            // Shrink z-pad rows in place to leave half-empty / freed pages.
            conn.execute(
                "UPDATE vectors SET vector = ?1 WHERE model = 'z-pad'",
                [&f16_blob],
            )
            .unwrap();
            assert_eq!(
                conn.query_row("PRAGMA page_size", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                4096
            );
        }

        assert!(VectorCache::needs_compaction(lib.root()).unwrap());
        assert!(!VectorCache::needs_f32_conversion(lib.root()).unwrap());
        let file_bytes = fs::metadata(&path).unwrap().len();
        let extra = tmp.path().join("journals");
        fs::create_dir_all(&extra).unwrap();

        let q = SearchQuery {
            text: Some("Lisbon".into()),
            mode: SearchMode::Semantic,
            query_vector: Some(QueryVector {
                model: "m".into(),
                vector: vec![0.5f32; 1024],
            }),
            ..SearchQuery::default()
        };
        let cursor = Index::open_readonly(lib.root())
            .unwrap()
            .search_page(&q, &CursorRequest::first(1))
            .unwrap()
            .next_cursor
            .unwrap();

        // 1. Insufficient free space on index volume -> Deferred, zero temp files.
        let required = file_bytes + COMPACT_HEADROOM_BYTES;
        assert_eq!(
            VectorCache::compact_migrated_cache(
                &lib,
                |_| Ok(required - 1),
                &[extra.as_path()],
                || false,
                || false,
            )
            .unwrap(),
            CompactOutcome::Deferred
        );
        assert!(VectorCache::needs_compaction(lib.root()).unwrap());
        assert!(staged_temps_in(lib.root()).is_empty());

        // 2. Insufficient free space on extra_space_paths -> Deferred.
        assert_eq!(
            VectorCache::compact_migrated_cache(
                &lib,
                |p| Ok(if p == extra.as_path() {
                    required - 1
                } else {
                    required + 1024
                }),
                &[extra.as_path()],
                || false,
                || false,
            )
            .unwrap(),
            CompactOutcome::Deferred
        );
        assert!(staged_temps_in(lib.root()).is_empty());

        // 3. Unknown free space (Err) -> Deferred, zero temp files.
        assert_eq!(
            VectorCache::compact_migrated_cache(
                &lib,
                |_| Err(Error::Internal("statvfs unavailable".into())),
                &[],
                || false,
                || false,
            )
            .unwrap(),
            CompactOutcome::Deferred
        );
        assert!(VectorCache::needs_compaction(lib.root()).unwrap());
        assert!(staged_temps_in(lib.root()).is_empty());

        // 4. Sufficient free space -> Compacted, shrinks, upgrades 4 KiB -> 32 KiB,
        //    preserves PageCursor, and keeps mode 0600 on Unix.
        assert_eq!(
            VectorCache::compact_migrated_cache(
                &lib,
                |_| Ok(required),
                &[extra.as_path()],
                || false,
                || false,
            )
            .unwrap(),
            CompactOutcome::Compacted
        );
        assert!(!VectorCache::needs_compaction(lib.root()).unwrap());
        assert!(staged_temps_in(lib.root()).is_empty());
        let after_bytes = fs::metadata(&path).unwrap().len();
        assert!(
            after_bytes < file_bytes,
            "expected shrink: before={file_bytes} after={after_bytes}"
        );
        let check_conn = Connection::open(&path).unwrap();
        let page_size: i64 = check_conn
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap();
        assert_eq!(page_size, 32768);
        drop(check_conn);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // PageCursor from before compaction stays valid afterwards.
        Index::open_readonly(lib.root())
            .unwrap()
            .search_page(&q, &CursorRequest::after(cursor, 1))
            .unwrap();
    }

    #[test]
    fn compaction_allows_concurrent_readonly_search_snapshot() {
        use crate::index::{Index, QueryVector, SearchMode, SearchQuery};

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let (meeting_id, hash) = seed_single_meeting_with_window(&lib);
        let mut unit = vec![0.0f32; 1024];
        unit[0] = 1.0;
        let mut entries: Vec<(String, String, Vec<f32>)> = vec![("m".into(), hash, unit.clone())];
        for i in 0..35usize {
            let mut v = vec![0.0f32; 1024];
            v[i % 1024] = 1.0;
            entries.push(("z-pad".into(), format!("pad-{i:04}"), v));
        }
        let borrowed: Vec<(&str, &str, Vec<f32>)> = entries
            .iter()
            .map(|(m, h, v)| (m.as_str(), h.as_str(), v.clone()))
            .collect();
        VectorCache::seed_v1_f32_for_test(lib.root(), &borrowed);
        VectorCache::convert_f32_in_turns(&lib, None, &mut None, || false).unwrap();
        assert!(VectorCache::needs_compaction(lib.root()).unwrap());

        let q = SearchQuery {
            text: Some("budget".into()),
            mode: SearchMode::Semantic,
            query_vector: Some(QueryVector {
                model: "m".into(),
                vector: unit,
            }),
            ..SearchQuery::default()
        };
        let ro = Index::open_readonly(lib.root()).unwrap();
        assert!(ro.vectors_attached());
        let outcome = ro
            .read_snapshot(|| {
                let first = ro.search(&q)?;
                assert_eq!(first.len(), 1);
                let outcome = VectorCache::compact_migrated_cache(
                    &lib,
                    |_| Ok(u64::MAX),
                    &[],
                    || false,
                    || false,
                )?;
                let second = ro.search(&q)?;
                assert_eq!(second.len(), 1);
                assert_eq!(second[0].meeting_id, meeting_id);
                Ok(outcome)
            })
            .unwrap();
        #[cfg(unix)]
        assert_eq!(outcome, CompactOutcome::Compacted);
        #[cfg(windows)]
        assert!(matches!(
            outcome,
            CompactOutcome::Compacted | CompactOutcome::Deferred
        ));
        assert!(staged_temps_in(lib.root()).is_empty());
    }

    #[test]
    fn compaction_defers_for_active_writer_and_preserves_pre_handoff_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let owned: Vec<(String, Vec<f32>)> = (0..36usize)
            .map(|i| {
                let mut v = vec![0.0f32; 1024];
                v[i % 1024] = 1.0;
                (format!("h-{i:04}"), v)
            })
            .collect();
        let borrowed: Vec<(&str, &str, Vec<f32>)> = owned
            .iter()
            .map(|(h, v)| ("m", h.as_str(), v.clone()))
            .collect();
        VectorCache::seed_v1_f32_for_test(lib.root(), &borrowed);
        VectorCache::convert_f32_in_turns(&lib, None, &mut None, || false).unwrap();
        assert!(VectorCache::needs_compaction(lib.root()).unwrap());

        // (a) Holding .lock defers immediately without creating staged temps.
        let lock_guard =
            crate::lock::LibraryLock::acquire(lib.root(), std::time::Duration::ZERO).unwrap();
        let outcome =
            VectorCache::compact_migrated_cache(&lib, |_| Ok(u64::MAX), &[], || false, || false)
                .unwrap();
        assert_eq!(outcome, CompactOutcome::Deferred);
        assert!(staged_temps_in(lib.root()).is_empty());
        drop(lock_guard);

        // (b) A writer bumping `revision` between VACUUM INTO and handoff defers
        //     handoff and preserves the new vector with zero leftover temps.
        let outcome = VectorCache::compact_migrated_cache_inner(
            &lib,
            |_| Ok(u64::MAX),
            &[],
            || false,
            || false,
            || {
                let mut cache = VectorCache::open(lib.root()).unwrap();
                lib.write(|tx| {
                    cache.insert(
                        tx,
                        "m",
                        &[("new-after-vacuum".into(), vec![0.0, 1.0, 0.0, 0.0])],
                    )
                })
                .unwrap();
            },
        )
        .unwrap();
        assert_eq!(outcome, CompactOutcome::Deferred);
        assert!(staged_temps_in(lib.root()).is_empty());
        assert!(VectorCache::needs_compaction(lib.root()).unwrap());
        let cache = VectorCache::open(lib.root()).unwrap();
        assert!(cache.get("m", "new-after-vacuum").unwrap().is_some());
    }

    #[test]
    fn convert_f32_in_turns_respects_max_batches_and_resumes_cursor() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let total_rows = DEFAULT_F32_MIGRATION_BATCH + 40;
        let owned: Vec<(String, Vec<f32>)> = (0..total_rows)
            .map(|i| (format!("h-{i:05}"), vec![1.0, 0.0]))
            .collect();
        let borrowed: Vec<(&str, &str, Vec<f32>)> = owned
            .iter()
            .map(|(h, v)| ("m", h.as_str(), v.clone()))
            .collect();
        VectorCache::seed_v1_f32_for_test(lib.root(), &borrowed);

        let mut cursor = None;
        let first =
            VectorCache::convert_f32_in_turns(&lib, Some(1), &mut cursor, || false).unwrap();
        assert_eq!(first, DEFAULT_F32_MIGRATION_BATCH);
        assert!(cursor.is_some());
        assert!(VectorCache::needs_f32_conversion(lib.root()).unwrap());

        let rest = VectorCache::convert_f32_in_turns(&lib, Some(1), &mut cursor, || false).unwrap();
        assert_eq!(rest, 40);
        assert!(cursor.is_none());
        assert!(!VectorCache::needs_f32_conversion(lib.root()).unwrap());
        assert!(VectorCache::needs_compaction(lib.root()).unwrap());
    }

    #[test]
    fn compaction_guards_wide_4096d_page_size_and_never_publishes_larger_copy() {
        // (a) Legacy v1 4 KiB-page cache with 4,096-d vectors (f16 payload > 8,000 B):
        //     full v1 -> convert_f32_in_turns -> compact_migrated_cache -> VectorCache::open
        //     must NOT promote to 32 KiB pages (would spill 32 KiB overflow pages)
        //     and must never leave the live file larger than before.
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let path = VectorCache::path(lib.root());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "PRAGMA page_size = 4096;
                 PRAGMA journal_mode = DELETE;
                 PRAGMA synchronous = OFF;",
            )
            .unwrap();
            conn.execute_batch(DDL).unwrap();
            conn.execute(
                "INSERT INTO meta(key, value) VALUES
                    ('schema_version', '1'),
                    ('instance', ?1),
                    ('revision', '5')",
                ["c".repeat(32)],
            )
            .unwrap();
            let blob = encode_f32_vector(&vec![0.25f32; 4096]);
            let mut stmt = conn
                .prepare("INSERT INTO vectors(model, text_sha256, dim, vector) VALUES ('m', ?1, 4096, ?2)")
                .unwrap();
            for i in 0..20usize {
                stmt.execute(params![format!("w-{i:04}"), &blob]).unwrap();
            }
        }
        let converted = VectorCache::convert_f32_in_turns(&lib, None, &mut None, || false).unwrap();
        assert_eq!(converted, 20);
        let bytes_before = fs::metadata(&path).unwrap().len();
        let outcome =
            VectorCache::compact_migrated_cache(&lib, |_| Ok(u64::MAX), &[], || false, || false)
                .unwrap();
        assert_eq!(outcome, CompactOutcome::Compacted);
        assert!(!VectorCache::needs_compaction(lib.root()).unwrap());
        assert!(staged_temps_in(lib.root()).is_empty());
        let bytes_after = fs::metadata(&path).unwrap().len();
        assert!(
            bytes_after < bytes_before,
            "4096-d compaction must shrink file: before={bytes_before} after={bytes_after}"
        );
        // Writable reopen must keep 4 KiB pages without re-VACUUMing to 32 KiB.
        let reopened = VectorCache::open(lib.root()).unwrap();
        assert_eq!(reopened.count(None).unwrap(), 20);
        let page_size: i64 = reopened
            .conn
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            page_size, 4096,
            "4096-d rows must not promote page_size to 32 KiB on compact or reopen"
        );
        drop(reopened);
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            bytes_after,
            "writable reopen must not grow compacted 4096-d cache"
        );

        // (b) Small already-packed 4 KiB-page cache where promoting to 32 KiB would
        //     make staged_bytes > file_bytes: clears f32_migration in place, does not
        //     publish the larger file, preserves revision, and returns NotNeeded.
        let tmp2 = tempfile::tempdir().unwrap();
        let lib2 = Library::open(tmp2.path()).unwrap();
        let path2 = VectorCache::path(lib2.root());
        fs::create_dir_all(path2.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path2).unwrap();
            conn.execute_batch(
                "PRAGMA page_size = 4096;
                 PRAGMA journal_mode = DELETE;
                 PRAGMA synchronous = OFF;",
            )
            .unwrap();
            conn.execute_batch(DDL).unwrap();
            conn.execute(
                "INSERT INTO meta(key, value) VALUES
                    ('schema_version', '2'),
                    ('instance', ?1),
                    ('revision', '9'),
                    ('f32_migration', 'compact')",
                ["d".repeat(32)],
            )
            .unwrap();
            let small_blob = encode_vector(&[0.5f32; 16]);
            conn.execute(
                "INSERT INTO vectors(model, text_sha256, dim, vector) VALUES ('m', 's-1', 16, ?1)",
                [&small_blob],
            )
            .unwrap();
        }
        let small_before = fs::metadata(&path2).unwrap().len();
        let outcome2 =
            VectorCache::compact_migrated_cache(&lib2, |_| Ok(u64::MAX), &[], || false, || false)
                .unwrap();
        assert_eq!(outcome2, CompactOutcome::NotNeeded);
        assert!(!VectorCache::needs_compaction(lib2.root()).unwrap());
        assert!(staged_temps_in(lib2.root()).is_empty());
        assert_eq!(fs::metadata(&path2).unwrap().len(), small_before);
        let check2 = Connection::open(&path2).unwrap();
        assert_eq!(
            check2
                .query_row("PRAGMA page_size", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            4096
        );
        assert_eq!(meta_get(&check2, "revision").unwrap().as_deref(), Some("9"));
    }

    #[test]
    fn convert_f32_in_turns_rechecks_cancel_inside_write_batch_turn() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let owned: Vec<(String, Vec<f32>)> = (0..5usize)
            .map(|i| (format!("h-{i:04}"), vec![1.0, 0.0, 0.0, 0.0]))
            .collect();
        let borrowed: Vec<(&str, &str, Vec<f32>)> = owned
            .iter()
            .map(|(h, v)| ("m", h.as_str(), v.clone()))
            .collect();
        VectorCache::seed_v1_f32_for_test(lib.root(), &borrowed);

        let guard = crate::lock::LibraryLock::acquire(lib.root(), Duration::ZERO).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let checks = Arc::new(AtomicUsize::new(0));
        let root = lib.root().to_path_buf();
        let handle = std::thread::spawn({
            let cancel = Arc::clone(&cancel);
            let checks = Arc::clone(&checks);
            move || {
                let worker_lib = Library::open_existing(root).unwrap();
                let mut cursor = None;
                VectorCache::convert_f32_in_turns(&worker_lib, None, &mut cursor, || {
                    checks.fetch_add(1, Ordering::SeqCst);
                    cancel.load(Ordering::SeqCst)
                })
            }
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while checks.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not reach lock wait"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        cancel.store(true, Ordering::SeqCst);
        drop(guard);

        let err = handle.join().unwrap().unwrap_err();
        assert_eq!(err.code(), "interrupted");
        assert_eq!(
            VectorCache::open(lib.root())
                .unwrap()
                .count_non_f16()
                .unwrap(),
            5
        );
    }

    #[test]
    fn compaction_aborts_mid_vacuum_on_defer_and_cancel() {
        use std::cell::Cell;

        let staged_file_len = |lib_root: &Path| -> Option<u64> {
            let index_dir = lib_root.join(paths::INDEX_DIR);
            staged_temps_in(lib_root)
                .into_iter()
                .find(|name| !name.ends_with("-journal"))
                .and_then(|name| fs::metadata(index_dir.join(name)).ok())
                .map(|m| m.len())
        };

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        // 2,000 × 4-d rows on a 32 KiB-page cache skips the <32 KiB payload scan
        // and exceeds SQLite's 4,096-opcode progress threshold inside VACUUM INTO.
        let owned: Vec<(String, Vec<f32>)> = (0..2_000usize)
            .map(|i| {
                let mut v = [0.0f32; 4];
                v[i % 4] = 1.0;
                (format!("h-{i:05}"), v.to_vec())
            })
            .collect();
        let borrowed: Vec<(&str, &str, Vec<f32>)> = owned
            .iter()
            .map(|(h, v)| ("m", h.as_str(), v.clone()))
            .collect();
        VectorCache::seed_v1_f32_for_test(lib.root(), &borrowed);
        VectorCache::convert_f32_in_turns(&lib, None, &mut None, || false).unwrap();
        assert!(VectorCache::needs_compaction(lib.root()).unwrap());
        let page_size: i64 = Connection::open(VectorCache::path(lib.root()))
            .unwrap()
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap();
        assert_eq!(page_size, 32768);

        // 1. Defer triggered inside VACUUM INTO progress handler (staged is still 0 B).
        let defer_calls = Cell::new(0usize);
        let staged_len_at_defer = Cell::new(None);
        let outcome = VectorCache::compact_migrated_cache(
            &lib,
            |_| Ok(u64::MAX),
            &[],
            || {
                let n = defer_calls.get() + 1;
                defer_calls.set(n);
                if n >= 2 {
                    staged_len_at_defer.set(staged_file_len(lib.root()));
                    true
                } else {
                    false
                }
            },
            || false,
        )
        .unwrap();
        assert_eq!(outcome, CompactOutcome::Deferred);
        assert_eq!(defer_calls.get(), 2);
        assert_eq!(
            staged_len_at_defer.get(),
            Some(0),
            "VACUUM INTO must abort before committing pages to staged"
        );
        assert!(VectorCache::needs_compaction(lib.root()).unwrap());
        assert!(staged_temps_in(lib.root()).is_empty());

        // 2. Cancellation triggered inside VACUUM INTO progress handler (staged is still 0 B).
        let cancel_calls = Cell::new(0usize);
        let staged_len_at_cancel = Cell::new(None);
        let err = VectorCache::compact_migrated_cache(
            &lib,
            |_| Ok(u64::MAX),
            &[],
            || false,
            || {
                let n = cancel_calls.get() + 1;
                cancel_calls.set(n);
                if n >= 2 {
                    staged_len_at_cancel.set(staged_file_len(lib.root()));
                    true
                } else {
                    false
                }
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), "interrupted");
        assert_eq!(cancel_calls.get(), 2);
        assert_eq!(
            staged_len_at_cancel.get(),
            Some(0),
            "VACUUM INTO must abort before committing pages to staged"
        );
        assert!(VectorCache::needs_compaction(lib.root()).unwrap());
        assert!(staged_temps_in(lib.root()).is_empty());
    }

    #[test]
    fn compaction_aborts_mid_payload_scan_on_cancel() {
        use std::cell::Cell;

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let path = VectorCache::path(lib.root());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "PRAGMA page_size = 4096;
                 PRAGMA journal_mode = DELETE;
                 PRAGMA synchronous = OFF;",
            )
            .unwrap();
            conn.execute_batch(DDL).unwrap();
            conn.execute(
                "INSERT INTO meta(key, value) VALUES
                    ('schema_version', '2'),
                    ('instance', ?1),
                    ('revision', '7'),
                    ('f32_migration', 'compact')",
                ["e".repeat(32)],
            )
            .unwrap();
            let blob = encode_vector(&[1.0, 0.0, 0.0, 0.0]);
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            {
                let mut stmt = conn
                    .prepare(
                        "INSERT INTO vectors(model, text_sha256, dim, vector) VALUES ('m', ?1, 4, ?2)",
                    )
                    .unwrap();
                for i in 0..2_000usize {
                    stmt.execute(params![format!("s-{i:05}"), &blob]).unwrap();
                }
            }
            conn.execute_batch("COMMIT").unwrap();
        }

        let cancel_calls = Cell::new(0usize);
        let saw_no_staged_yet = Cell::new(false);
        let err = VectorCache::compact_migrated_cache(
            &lib,
            |_| Ok(u64::MAX),
            &[],
            || false,
            || {
                let n = cancel_calls.get() + 1;
                cancel_calls.set(n);
                if n >= 2 {
                    // Abort fires inside the max_payload scan before StagedFile
                    // or VACUUM INTO is even started.
                    saw_no_staged_yet.set(staged_temps_in(lib.root()).is_empty());
                    true
                } else {
                    false
                }
            },
        )
        .unwrap_err();
        assert_eq!(err.code(), "interrupted");
        assert_eq!(cancel_calls.get(), 2);
        assert!(
            saw_no_staged_yet.get(),
            "4 KiB payload scan must abort before creating staged file or starting VACUUM INTO"
        );
        assert!(VectorCache::needs_compaction(lib.root()).unwrap());
        assert!(staged_temps_in(lib.root()).is_empty());
    }

    #[test]
    fn fresh_wide_4096d_cache_selects_4k_pages_without_overflow_and_keeps_existing_files() {
        let page_size_of = |cache: &VectorCache| -> i64 {
            cache
                .conn
                .query_row("PRAGMA page_size", [], |r| r.get(0))
                .unwrap()
        };

        // 1. Fresh 4,096-d batch starting from a missing cache picks 4 KiB pages
        //    and avoids the ~4x 32 KiB overflow-page bloat.
        let tmp_4k = tempfile::tempdir().unwrap();
        let lib_4k = Library::open(tmp_4k.path()).unwrap();
        let model = "wide-4096-model";
        let wide_entries: Vec<(String, Vec<f32>)> = (0..50usize)
            .map(|i| (format!("{i:064x}"), vec![0.25f32; 4096]))
            .collect();
        assert!(!VectorCache::path(lib_4k.root()).exists());
        lib_4k
            .write(|tx| {
                VectorCache::open_for_batch(tx.root(), model, &wide_entries)?
                    .insert_owned(tx, model, wide_entries.clone())
                    .map(|_| ())
            })
            .unwrap();
        let opened_4k = VectorCache::open(lib_4k.root()).unwrap();
        assert_eq!(page_size_of(&opened_4k), 4096);
        assert_eq!(opened_4k.count(Some(model)).unwrap(), 50);
        let got = opened_4k
            .get(model, &wide_entries[0].0)
            .unwrap()
            .expect("stored wide vector");
        assert_eq!(got.len(), 4096);
        drop(opened_4k);
        let bytes_4k = fs::metadata(VectorCache::path(lib_4k.root()))
            .unwrap()
            .len();

        // Compare against a 32 KiB-page cache holding the exact same 50 rows.
        let tmp_32k = tempfile::tempdir().unwrap();
        let lib_32k = Library::open(tmp_32k.path()).unwrap();
        lib_32k
            .write(|tx| {
                VectorCache::open(tx.root())?
                    .insert_owned(tx, model, wide_entries.clone())
                    .map(|_| ())
            })
            .unwrap();
        let bytes_32k = fs::metadata(VectorCache::path(lib_32k.root()))
            .unwrap()
            .len();
        assert!(
            bytes_4k * 3 < bytes_32k,
            "fresh 4 KiB wide cache should be >3x smaller than 32 KiB overflow layout: 4k={bytes_4k} 32k={bytes_32k}"
        );

        // 2. Narrow batch (1,024-d) picks 32 KiB pages; exact 8,000 B boundary holds.
        let hash64 = "a".repeat(64);
        assert_eq!(
            fresh_page_size(max_batch_payload_bytes(
                "mm",
                &[(hash64.clone(), vec![1.0; 3967])]
            )),
            32_768
        );
        assert_eq!(
            fresh_page_size(max_batch_payload_bytes(
                "mmm",
                &[(hash64.clone(), vec![1.0; 3967])]
            )),
            4_096
        );
        let tmp_narrow = tempfile::tempdir().unwrap();
        let lib_narrow = Library::open(tmp_narrow.path()).unwrap();
        let narrow_entries = vec![(hash64.clone(), vec![1.0f32; 1024])];
        lib_narrow
            .write(|tx| {
                VectorCache::open_for_batch(tx.root(), "narrow-1024", &narrow_entries)?
                    .insert_owned(tx, "narrow-1024", narrow_entries.clone())
                    .map(|_| ())
            })
            .unwrap();
        assert_eq!(
            page_size_of(&VectorCache::open(lib_narrow.root()).unwrap()),
            32_768
        );

        // 3. Existing files keep their existing page size regardless of new batch width.
        let existing_32k =
            VectorCache::open_for_batch(lib_narrow.root(), model, &wide_entries[..1]).unwrap();
        assert_eq!(page_size_of(&existing_32k), 32_768);
        let existing_4k =
            VectorCache::open_for_batch(lib_4k.root(), "narrow-1024", &narrow_entries).unwrap();
        assert_eq!(page_size_of(&existing_4k), 4_096);

        // 4. Corrupt cache recreated via open_for_batch with wide rows also picks 4 KiB.
        let tmp_corrupt = tempfile::tempdir().unwrap();
        let lib_corrupt = Library::open(tmp_corrupt.path()).unwrap();
        let cpath = VectorCache::path(lib_corrupt.root());
        fs::create_dir_all(cpath.parent().unwrap()).unwrap();
        fs::write(&cpath, b"not a sqlite database").unwrap();
        let recreated =
            VectorCache::open_for_batch(lib_corrupt.root(), model, &wide_entries[..1]).unwrap();
        assert_eq!(page_size_of(&recreated), 4_096);
    }

    #[test]
    fn windows_rename_busy_matches_access_denied_and_sharing_violation() {
        assert!(is_windows_rename_busy_code(
            &std::io::Error::from_raw_os_error(5)
        ));
        assert!(is_windows_rename_busy_code(
            &std::io::Error::from_raw_os_error(32)
        ));
        assert!(!is_windows_rename_busy_code(
            &std::io::Error::from_raw_os_error(2)
        ));
        assert!(!is_windows_rename_busy_code(&std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "broken pipe",
        )));
        #[cfg(not(windows))]
        for code in [5, 32] {
            assert!(
                !is_windows_rename_busy(&std::io::Error::from_raw_os_error(code)),
                "non-Windows errno {code} must never trigger Windows rename deferral"
            );
        }
    }

    #[test]
    fn present_readonly_never_creates_migrates_or_deletes_cache() {
        // 1. Absent cache: returns empty and creates neither `.index/` nor file.
        let bare = tempfile::tempdir().unwrap();
        assert!(
            VectorCache::present_readonly(bare.path(), "m", ["h1"])
                .unwrap()
                .is_empty()
        );
        assert!(!VectorCache::path(bare.path()).exists());
        assert!(!bare.path().join(paths::INDEX_DIR).exists());

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let path = VectorCache::path(lib.root());
        assert!(
            VectorCache::present_readonly(lib.root(), "m", ["h1"])
                .unwrap()
                .is_empty()
        );
        assert!(!path.exists());

        // 2. Zero-byte file: returns empty and stays zero bytes.
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"").unwrap();
        assert!(
            VectorCache::present_readonly(lib.root(), "m", ["h1"])
                .unwrap()
                .is_empty()
        );
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);

        // 3. Corrupt database + rollback journal: returns empty and leaves both untouched.
        let journal = journal_path_for(&path);
        fs::write(&path, b"corrupt vectors bytes").unwrap();
        fs::write(&journal, b"journal bytes").unwrap();
        assert!(
            VectorCache::present_readonly(lib.root(), "m", ["h1"])
                .unwrap()
                .is_empty()
        );
        assert_eq!(fs::read(&path).unwrap(), b"corrupt vectors bytes");
        assert_eq!(fs::read(&journal).unwrap(), b"journal bytes");
        fs::remove_file(&path).unwrap();
        fs::remove_file(&journal).unwrap();

        // 4. Incompatible schema version: returns empty and never drops tables.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(DDL).unwrap();
            conn.execute(
                "INSERT INTO meta(key, value) VALUES ('schema_version', '99')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO vectors(model, text_sha256, dim, vector) VALUES ('m', 'h1', 2, X'0000803F00000000')",
                [],
            )
            .unwrap();
        }
        assert!(
            VectorCache::present_readonly(lib.root(), "m", ["h1"])
                .unwrap()
                .is_empty()
        );
        {
            let conn =
                Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            assert_eq!(
                meta_get(&conn, "schema_version").unwrap().as_deref(),
                Some("99")
            );
            let count: i64 = conn
                .query_row("SELECT count(*) FROM vectors", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 1);
        }
        fs::remove_file(&path).unwrap();

        // 5. Legacy v1 cache: reads present hashes without migrating schema_version to 2.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(DDL).unwrap();
            conn.execute(
                "INSERT INTO meta(key, value) VALUES ('schema_version', '1')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO vectors(model, text_sha256, dim, vector) VALUES ('m', 'h1', 2, X'0000803F00000000')",
                [],
            )
            .unwrap();
        }
        assert_eq!(
            VectorCache::present_readonly(lib.root(), "m", ["h1", "h2"]).unwrap(),
            HashSet::from(["h1".to_owned()])
        );
        {
            let conn =
                Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            assert_eq!(
                meta_get(&conn, "schema_version").unwrap().as_deref(),
                Some("1")
            );
        }
        fs::remove_file(&path).unwrap();

        // 6. Legacy v1 cache missing `vectors` table: returns empty conservatively.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO meta(key, value) VALUES ('schema_version', '1');",
            )
            .unwrap();
        }
        assert!(
            VectorCache::present_readonly(lib.root(), "m", ["h1"])
                .unwrap()
                .is_empty()
        );
        fs::remove_file(&path).unwrap();

        // 7. Genuine hot rollback journal (v1 and v2): hits SQLITE_READONLY_ROLLBACK
        // on read-only open, returns empty conservatively, and leaves the hot
        // journal untouched for locked recovery.
        for already_v2 in [false, true] {
            let hot_tmp = tempfile::tempdir().unwrap();
            let hot_lib = Library::open(hot_tmp.path()).unwrap();
            let hot_path = VectorCache::path(hot_lib.root());
            let hot_journal = journal_path_for(&hot_path);
            VectorCache::seed_hot_rollback_journal_for_test(
                hot_lib.root(),
                &[("m", "h1", vec![1.0, 0.0, 0.0, 0.0])],
                already_v2,
            );
            let journal_before = fs::read(&hot_journal).unwrap();
            let ro = Connection::open_with_flags(
                &hot_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .unwrap();
            let err = meta_get(&ro, "schema_version").unwrap_err();
            assert_eq!(
                err.sqlite_error().map(|e| e.extended_code),
                Some(rusqlite::ffi::SQLITE_READONLY_ROLLBACK),
                "already_v2={already_v2}"
            );
            drop(ro);
            assert!(
                VectorCache::present_readonly(hot_lib.root(), "m", ["h1"])
                    .unwrap()
                    .is_empty(),
                "already_v2={already_v2}"
            );
            assert_eq!(
                fs::read(&hot_journal).unwrap(),
                journal_before,
                "hot rollback journal must stay untouched (already_v2={already_v2})"
            );
        }

        // 8. Current v2 cache: returns exact present hashes.
        lib.write(|tx| {
            let mut cache = VectorCache::open(tx.root())?;
            cache.insert(tx, "m", &[("h1".into(), vec![1.0, 0.0])])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            VectorCache::present_readonly(lib.root(), "m", ["h1", "h2"]).unwrap(),
            HashSet::from(["h1".to_owned()])
        );
    }
}
