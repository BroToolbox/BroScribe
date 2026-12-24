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
use std::sync::OnceLock;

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
pub const VECTOR_F32_MIGRATION_BATCH: usize = 512;

const F32_MIGRATION_KEY: &str = "f32_migration";
const F32_CURSOR_MODEL_KEY: &str = "f32_cursor_model";
const F32_CURSOR_HASH_KEY: &str = "f32_cursor_hash";
const F32_MIGRATION_ROWS: &str = "rows";
const F32_MIGRATION_COMPACT: &str = "compact";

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
        let dir = lib_root.join(paths::INDEX_DIR);
        fs::create_dir_all(&dir).map_err(|e| Error::io_at(&dir, e))?;
        let path = Self::path(lib_root);
        match open_conn(&path) {
            Ok(conn) => Ok(Self { conn }),
            Err(e)
                if matches!(
                    e.sqlite_error_code(),
                    Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
                ) =>
            {
                for p in [path.clone(), path.with_extension("sqlite-journal")] {
                    match fs::remove_file(&p) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(Error::io_at(&p, e)),
                    }
                }
                open_conn(&path).map(|conn| Self { conn }).map_err(db)
            }
            Err(e) => Err(db(e)),
        }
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
    /// converted to `f16` (or freed space waiting to be reclaimed). Read-only:
    /// takes no library lock, never creates files and never writes.
    pub fn needs_f32_conversion(lib_root: &Path) -> Result<bool> {
        let path = Self::path(lib_root);
        if !path.is_file() {
            return Ok(false);
        }
        let ignorable = |e: &rusqlite::Error| {
            matches!(
                e.sqlite_error_code(),
                Some(
                    ErrorCode::NotADatabase
                        | ErrorCode::DatabaseCorrupt
                        | ErrorCode::CannotOpen
                        | ErrorCode::Unknown
                )
            )
        };
        let conn = match Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            Ok(conn) => conn,
            Err(e) if ignorable(&e) => return Ok(false),
            Err(e) => return Err(db(e)),
        };
        conn.busy_timeout(BUSY_TIMEOUT).map_err(db)?;
        let version = match meta_get(&conn, "schema_version") {
            Ok(v) => v,
            Err(e) if ignorable(&e) => return Ok(false),
            Err(e) => return Err(db(e)),
        };
        match version.as_deref().and_then(|v| v.parse::<u32>().ok()) {
            Some(LEGACY_F32_SCHEMA_VERSION) => Ok(conn
                .query_row("SELECT EXISTS(SELECT 1 FROM vectors)", [], |r| r.get(0))
                .unwrap_or(false)),
            Some(CACHE_SCHEMA_VERSION) => Ok(matches!(
                meta_get(&conn, F32_MIGRATION_KEY).map_err(db)?.as_deref(),
                Some(F32_MIGRATION_ROWS | F32_MIGRATION_COMPACT)
            )),
            _ => Ok(false),
        }
    }

    /// Converts up to `limit` legacy `f32` rows (`length(vector) = dim * 4`)
    /// to IEEE 754 `f16` (`dim * 2` bytes) in one short `Immediate`
    /// transaction, advancing a resumable primary-key cursor in `meta`.
    ///
    /// Bumps the cache `revision` only when at least one row changes, so
    /// no-op calls preserve active semantic/hybrid cursors. Once no `f32`
    /// rows remain, packs half-empty B-tree and freed pages (`VACUUM` with
    /// file-backed temp storage) and clears the migration state; a disk-full
    /// or lock failure during compaction leaves all converted `f16` rows
    /// durable and retries compaction on the next call.
    pub fn convert_f32_batch(&mut self, _tx: &WriteTx<'_>, limit: usize) -> Result<usize> {
        if limit == 0 {
            return Ok(0);
        }
        match meta_get(&self.conn, F32_MIGRATION_KEY)
            .map_err(db)?
            .as_deref()
        {
            None => return Ok(0),
            Some(F32_MIGRATION_COMPACT) => {
                self.finish_compaction()?;
                return Ok(0);
            }
            Some(F32_MIGRATION_ROWS) => {}
            Some(_) => return self.clear_migration_meta().map(|()| 0),
        }

        let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let t = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db)?;
        let cursor = meta_get(&t, F32_CURSOR_MODEL_KEY)
            .map_err(db)?
            .zip(meta_get(&t, F32_CURSOR_HASH_KEY).map_err(db)?);
        let mut rows: Vec<(String, String, i64, Vec<u8>)> = {
            // Two queries so SQLite uses a PRIMARY KEY seek instead of a scan.
            let (sql, params): (&str, Vec<&dyn rusqlite::ToSql>) = match &cursor {
                Some((cm, ch)) => (
                    "SELECT model, text_sha256, dim, vector FROM vectors
                     WHERE (model, text_sha256) > (?1, ?2) AND dim > 0 AND length(vector) = dim * 4
                     ORDER BY model, text_sha256 LIMIT ?3",
                    vec![cm, ch, &fetch_limit],
                ),
                None => (
                    "SELECT model, text_sha256, dim, vector FROM vectors
                     WHERE dim > 0 AND length(vector) = dim * 4
                     ORDER BY model, text_sha256 LIMIT ?1",
                    vec![&fetch_limit],
                ),
            };
            let mut stmt = t.prepare_cached(sql).map_err(db)?;
            stmt.query_map(params.as_slice(), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)?
        };

        let has_more = rows.len() > limit;
        if has_more {
            rows.truncate(limit);
        }
        let mut converted = 0usize;
        let mut byte_buf = Vec::new();
        let mut last_key: Option<(String, String)> = None;
        {
            let mut update = t
                .prepare_cached(
                    "UPDATE vectors SET vector = ?3 WHERE model = ?1 AND text_sha256 = ?2",
                )
                .map_err(db)?;
            for (model, hash, dim, blob) in rows {
                if usize::try_from(dim).ok().and_then(|d| d.checked_mul(4)) == Some(blob.len()) {
                    f32_blob_to_f16_into(&blob, &mut byte_buf);
                    update
                        .execute(params![model, hash, byte_buf.as_slice()])
                        .map_err(db)?;
                    converted += 1;
                }
                last_key = Some((model, hash));
            }
        }

        if has_more {
            if let Some((last_model, last_hash)) = last_key {
                t.execute(
                    "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2), (?3, ?4)",
                    [
                        F32_CURSOR_MODEL_KEY,
                        last_model.as_str(),
                        F32_CURSOR_HASH_KEY,
                        last_hash.as_str(),
                    ],
                )
                .map_err(db)?;
            }
        } else {
            t.execute(
                "DELETE FROM meta WHERE key IN (?1, ?2)",
                [F32_CURSOR_MODEL_KEY, F32_CURSOR_HASH_KEY],
            )
            .map_err(db)?;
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

        if !has_more {
            self.finish_compaction()?;
        }
        Ok(converted)
    }

    fn finish_compaction(&mut self) -> Result<()> {
        reclaim_space(&self.conn).map_err(db)?;
        self.clear_migration_meta()
    }

    fn clear_migration_meta(&mut self) -> Result<()> {
        let t = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db)?;
        t.execute(
            "DELETE FROM meta WHERE key IN (?1, ?2, ?3)",
            [F32_MIGRATION_KEY, F32_CURSOR_MODEL_KEY, F32_CURSOR_HASH_KEY],
        )
        .map_err(db)?;
        t.commit().map_err(db)?;
        Ok(())
    }

    /// Converts legacy `f32` vectors to `f16` in short batches, yielding the
    /// library writer lock between turns so recordings and edits go first.
    /// Never calls an embedding model or remote provider.
    pub fn convert_f32_in_turns(
        lib: &Library,
        limit: usize,
        mut cancelled: impl FnMut() -> bool,
    ) -> Result<usize> {
        if limit == 0 || !Self::needs_f32_conversion(lib.root())? {
            return Ok(0);
        }
        let mut total = 0usize;
        while Self::needs_f32_conversion(lib.root())? {
            if cancelled() {
                return Err(Error::Service {
                    code: "interrupted",
                    message: "search vector migration was interrupted; completed batches were kept"
                        .into(),
                });
            }
            let converted = lib.write_batch_turn(|tx| {
                let mut cache = Self::open(tx.root())?;
                cache.convert_f32_batch(tx, limit)
            })?;
            total += converted;
        }
        Ok(total)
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
        let _ = fs::remove_file(path.with_extension("sqlite-journal"));
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA page_size = 32768;
             PRAGMA journal_mode = DELETE;
             PRAGMA synchronous = OFF;
             CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE vectors(
                 model TEXT NOT NULL,
                 text_sha256 TEXT NOT NULL,
                 dim INTEGER NOT NULL,
                 vector BLOB NOT NULL,
                 PRIMARY KEY(model, text_sha256)
             ) WITHOUT ROWID;
             CREATE INDEX vectors_text ON vectors(text_sha256);",
        )
        .unwrap();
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
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    }
}

/// Dot product of the stored (unit) blob with the unit query `q`; `None`
/// when the blob length matches neither `f16` (`q.len() * 2`) nor legacy v1
/// `f32` (`q.len() * 4`). Callers that read from `vectors` filter by
/// `dim = q.len()` so a `2*D`-dim `f16` blob can never alias a `D`-dim `f32`
/// query. Uses explicit NEON (aarch64) or AVX2+FMA(+F16C) (x86_64)
/// intrinsics with unaligned loads and an 8-lane scalar fallback.
pub(super) fn dot_blob(blob: &[u8], q: &[f32]) -> Option<f32> {
    if blob.len() == q.len() * 2 {
        #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
        {
            // SAFETY: Base ARMv8.0 NEON (including `fcvtl`/`fcvtl2`) is
            // mandatory on aarch64; `blob.len() == q.len() * 2` was verified
            // above and all blob loads use unaligned `vld1q_u8`/`vld1_u8`.
            return Some(unsafe { dot_blob_f16_neon(blob, q) });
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
                return Some(unsafe { dot_blob_f16_avx2(blob, q) });
            }
        }
        #[allow(unreachable_code)]
        return Some(dot_blob_f16_scalar(blob, q));
    }
    if blob.len() == q.len() * 4 {
        return Some(dot_blob_f32_scalar(blob, q));
    }
    None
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
fn f16_lut() -> &'static [f32; 65536] {
    static LUT: OnceLock<Box<[f32; 65536]>> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = vec![0.0f32; 65536].into_boxed_slice();
        for (i, slot) in table.iter_mut().enumerate() {
            *slot = f16_to_f32(i as u16);
        }
        table.try_into().expect("65536 entries")
    })
}

#[allow(dead_code)]
fn dot_blob_f16_scalar(blob: &[u8], q: &[f32]) -> f32 {
    let lut = f16_lut();
    let (chunks, _) = blob.as_chunks::<2>();
    let mut acc = [0.0f32; 8];
    let n8 = (q.len() / 8) * 8;
    let mut i = 0;
    while i < n8 {
        for lane in 0..8 {
            acc[lane] += lut[usize::from(u16::from_le_bytes(chunks[i + lane]))] * q[i + lane];
        }
        i += 8;
    }
    let mut sum = ((acc[0] + acc[1]) + (acc[2] + acc[3])) + ((acc[4] + acc[5]) + (acc[6] + acc[7]));
    while i < q.len() {
        sum += lut[usize::from(u16::from_le_bytes(chunks[i]))] * q[i];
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

/// Packs half-empty B-tree pages and freed pages after `f32`→`f16` conversion
/// without spiking RAM on large caches (`VACUUM` uses `temp_store = FILE`).
fn reclaim_space(conn: &Connection) -> rusqlite::Result<()> {
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    conn.execute_batch("PRAGMA temp_store = FILE;")?;
    let res = if page_size < 32768 {
        conn.execute_batch("PRAGMA page_size = 32768; VACUUM;")
    } else {
        conn.execute_batch("VACUUM;")
    };
    let _ = conn.execute_batch("PRAGMA temp_store = MEMORY;");
    res
}

/// Opens (creating) the cache database and brings its layout up to date.
fn open_conn(path: &Path) -> rusqlite::Result<Connection> {
    let mut conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    if pages == 0 {
        // `vectors` is a WITHOUT ROWID table (index B-tree), so SQLite's inline
        // cell limit is `(page_size - 12) * 64 / 255 - 23`: 1,002 B at 4 KiB
        // and 4,086 B at 16 KiB (just short of a 1024-d f32 row, which spills a
        // full 16 KiB overflow page). 32 KiB pages give an 8,197 B inline limit,
        // keeping 384-d, 768-d, 1024-d, and 1536-d vectors inline with zero
        // overflow pages.
        conn.execute_batch("PRAGMA page_size = 32768;")?;
    } else if page_size < 32768 && pages <= 4096 {
        // Upgrade small existing caches (<= 16 MiB) in place without blocking
        // startup on multi-GB libraries; ignore lock contention with readers.
        let _ = conn.execute_batch("PRAGMA page_size = 32768; VACUUM;");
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
            t.execute(
                "DELETE FROM meta WHERE key IN (?1, ?2)",
                [F32_CURSOR_MODEL_KEY, F32_CURSOR_HASH_KEY],
            )?;
        }
    } else if version.as_deref() != Some(expected_version.as_str()) {
        t.execute_batch("DROP TABLE vectors")?;
        t.execute_batch(DDL)?;
        t.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('schema_version', ?1)",
            [expected_version],
        )?;
        t.execute(
            "DELETE FROM meta WHERE key IN ('instance', 'revision', ?1, ?2, ?3)",
            [F32_MIGRATION_KEY, F32_CURSOR_MODEL_KEY, F32_CURSOR_HASH_KEY],
        )?;
    }
    t.execute(
        "INSERT OR IGNORE INTO meta(key, value) VALUES ('instance', ?1)",
        [format!("{:032x}", rand::random::<u128>())],
    )?;
    t.commit()?;
    let current_page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    let current_pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    if current_page_size < 32768 && current_pages <= 4096 {
        let _ = conn.execute_batch("PRAGMA page_size = 32768; VACUUM;");
    }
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
        // Add extra v1 rows so reclaiming freed pages measurably shrinks the file.
        for i in 0..35usize {
            entries.push(("extra".to_owned(), format!("pad-{i:04}"), basis(100 + i)));
        }
        let borrowed: Vec<(&str, &str, Vec<f32>)> = entries
            .iter()
            .map(|(m, h, v)| (m.as_str(), h.as_str(), v.clone()))
            .collect();
        VectorCache::seed_v1_f32_for_test(lib.root(), &borrowed);
        let size_before = fs::metadata(VectorCache::path(lib.root())).unwrap().len();
        assert!(VectorCache::needs_f32_conversion(lib.root()).unwrap());

        let q = SearchQuery {
            text: Some("budget".into()),
            mode: SearchMode::Semantic,
            query_vector: Some(QueryVector {
                model: "m".into(),
                vector: basis(0),
            }),
            ..SearchQuery::default()
        };
        // 1. Read-only search answers BEFORE any write touches v1 vectors.sqlite.
        let ro = Index::open_readonly(lib.root()).unwrap();
        assert!(ro.vectors_attached());
        let before_hits = ro.search(&q).unwrap();
        assert_eq!(before_hits.len(), 5);
        assert_eq!(before_hits[0].meeting_id, pending[0].meeting_id);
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
                 WHERE (model, text_sha256) > ('extra', 'pad-0001')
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

        // 3. Partial batch conversion (limit = 2) converts 2 rows, bumps revision,
        //    and leaves mixed f16 + f32 rows searchable.
        let mid_cursor = Index::open_readonly(lib.root())
            .unwrap()
            .search_page(&q, &CursorRequest::first(2))
            .unwrap()
            .next_cursor
            .unwrap();
        let converted_1 = lib.write(|tx| cache.convert_f32_batch(tx, 2)).unwrap();
        assert_eq!(converted_1, 2);
        assert!(VectorCache::needs_f32_conversion(lib.root()).unwrap());
        let stale_err = Index::open_readonly(lib.root())
            .unwrap()
            .search_page(&q, &CursorRequest::after(mid_cursor, 2))
            .unwrap_err();
        assert_eq!(stale_err.code(), crate::index::CURSOR_STALE);
        let mid_hits = Index::open_readonly(lib.root())
            .unwrap()
            .search(&q)
            .unwrap();
        assert_eq!(mid_hits[0].meeting_id, pending[0].meeting_id);

        // 4. Simulated failure (e.g. disk full / crash mid-batch) rolls back cleanly
        //    without corrupting converted or unconverted rows, and resumes on reopen.
        cache
            .conn
            .execute_batch(
                "CREATE TRIGGER fail_convert BEFORE UPDATE ON vectors
                 BEGIN SELECT RAISE(ABORT, 'simulated disk full'); END;",
            )
            .unwrap();
        assert!(lib.write(|tx| cache.convert_f32_batch(tx, 2)).is_err());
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

        // Resume across turns in batches of 7 until all rows are f16 and compacted.
        let rest = VectorCache::convert_f32_in_turns(&lib, 7, || false).unwrap();
        assert_eq!(rest, 38);
        assert!(!VectorCache::needs_f32_conversion(lib.root()).unwrap());

        let mut cache = VectorCache::open(lib.root()).unwrap();
        let remaining_f32: i64 = cache
            .conn
            .query_row(
                "SELECT count(*) FROM vectors WHERE length(vector) != dim * 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_f32, 0);
        let size_after = fs::metadata(VectorCache::path(lib.root())).unwrap().len();
        assert!(
            size_after < size_before,
            "expected vectors.sqlite to shrink: before={size_before} after={size_after}"
        );

        // 5. Post-migration search matches, deferred compaction retries without
        //    bumping revision, and steady-state no-op batches preserve cursors.
        let after_hits = Index::open_readonly(lib.root())
            .unwrap()
            .search(&q)
            .unwrap();
        assert_eq!(after_hits[0].meeting_id, pending[0].meeting_id);
        let steady_cursor = Index::open_readonly(lib.root())
            .unwrap()
            .search_page(&q, &CursorRequest::first(2))
            .unwrap()
            .next_cursor
            .unwrap();
        // Simulate interrupted compaction (e.g. after disk full): retry clears
        // `f32_migration` without rescanning rows or invalidating cursors.
        cache
            .conn
            .execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                [F32_MIGRATION_KEY, F32_MIGRATION_COMPACT],
            )
            .unwrap();
        assert!(VectorCache::needs_f32_conversion(lib.root()).unwrap());
        assert_eq!(lib.write(|tx| cache.convert_f32_batch(tx, 10)).unwrap(), 0);
        assert!(!VectorCache::needs_f32_conversion(lib.root()).unwrap());
        assert_eq!(lib.write(|tx| cache.convert_f32_batch(tx, 10)).unwrap(), 0);
        Index::open_readonly(lib.root())
            .unwrap()
            .search_page(&q, &CursorRequest::after(steady_cursor, 2))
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
}
