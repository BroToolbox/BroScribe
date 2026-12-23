//! Text-vector cache: `.index/vectors.sqlite` (plan §9.1).
//!
//! Vectors are derived data keyed by (text-model key, SHA-256 of a window's
//! text), so they survive `index rebuild` and a speaker or person rename
//! never needs a new embedding. Deleting `.index/` only costs recomputing
//! them. Vectors are stored L2-normalised as little-endian `f32`.
//!
//! The cache uses a rollback journal (not WAL) so search connections can
//! `ATTACH` it read-only without creating `-shm`/`-wal` files. Writes need
//! a [`WriteTx`] and are short: embeddings are computed before the lock is
//! taken.
//!
//! Like the index, the cache has an identity in `meta` (a random
//! `instance`, new whenever the cache is created or recreated, and a
//! `revision` every insert or prune moves): semantic and hybrid page
//! cursors ([`super::PageCursor`]) are bound to it.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params};

use super::{BUSY_TIMEOUT, db, schema};
use crate::{Error, Result, WriteTx, paths};

/// Relative to the library root.
pub const VECTORS_DB: &str = ".index/vectors.sqlite";

/// Version of the cache layout; another version is dropped and recreated.
pub(super) const CACHE_SCHEMA_VERSION: u32 = 1;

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

    /// The stored vector, if any.
    #[cfg(test)]
    pub(crate) fn get(&self, model: &str, text_sha256: &str) -> Result<Option<Vec<f32>>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT vector FROM vectors WHERE model = ?1 AND text_sha256 = ?2")
            .map_err(db)?;
        let blob: Option<Vec<u8>> = stmt
            .query_row(params![model, text_sha256], |r| r.get(0))
            .optional()
            .map_err(db)?;
        blob.map(|b| decode_vector(&b)).transpose()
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
    /// in-SQLite anti-join against `idx.windows(text_sha256)` (`windows_text`)
    /// so large libraries never allocate a full `HashSet<String>` of all
    /// window hashes in RAM and never take a WAL write lock on `index_path`.
    pub(crate) fn prune_against_index(
        &mut self,
        _tx: &WriteTx<'_>,
        index_path: &Path,
    ) -> Result<usize> {
        if index_path.to_str().is_none() {
            return Err(Error::InvalidInput(format!(
                "index path is not valid UTF-8: {}",
                index_path.display()
            )));
        }
        if !index_path.is_file() {
            return Err(Error::NotFound(index_path.display().to_string()));
        }
        self.conn
            .execute("ATTACH DATABASE ?1 AS idx", [readonly_uri(index_path)])
            .map_err(db)?;
        let result = (|| {
            // Prefer an ordered covering-index `EXCEPT` merge between
            // `main.vectors_text` and `idx.windows_text` so pruning avoids
            // scanning the inline vector B-tree or probing `windows` per row.
            let can_merge_diff = (|| -> rusqlite::Result<bool> {
                let has_vec: bool = self.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM main.sqlite_master WHERE type = 'index' AND name = 'vectors_text')",
                    [],
                    |r| r.get(0),
                )?;
                let has_win: bool = self.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM idx.sqlite_master WHERE type = 'index' AND name = 'windows_text')",
                    [],
                    |r| r.get(0),
                )?;
                Ok(has_vec && has_win)
            })()
            .map_err(db)?;

            // Check before acquiring a write transaction so no-op prunes avoid
            // locking and fsyncing.
            let has_stale: bool = if can_merge_diff {
                self.conn
                    .query_row(
                        "SELECT EXISTS(
                             SELECT text_sha256 FROM main.vectors INDEXED BY vectors_text
                             EXCEPT
                             SELECT text_sha256 FROM idx.windows INDEXED BY windows_text
                         )",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(db)?
            } else {
                self.conn
                    .query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM main.vectors
                             WHERE NOT EXISTS (
                                 SELECT 1 FROM idx.windows w
                                 WHERE w.text_sha256 = main.vectors.text_sha256
                             )
                         )",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(db)?
            };
            if !has_stale {
                return Ok(0);
            }
            let t = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db)?;
            let removed = if can_merge_diff {
                t.execute(
                    "DELETE FROM main.vectors
                     WHERE text_sha256 IN (
                         SELECT text_sha256 FROM main.vectors INDEXED BY vectors_text
                         EXCEPT
                         SELECT text_sha256 FROM idx.windows INDEXED BY windows_text
                     )",
                    [],
                )
                .map_err(db)?
            } else {
                t.execute(
                    "DELETE FROM main.vectors
                     WHERE NOT EXISTS (
                         SELECT 1 FROM idx.windows w WHERE w.text_sha256 = main.vectors.text_sha256
                     )",
                    [],
                )
                .map_err(db)?
            };
            if removed > 0 {
                schema::bump_revision(&t)?;
            }
            t.commit().map_err(db)?;
            Ok(removed)
        })();
        let _ = self.conn.execute("DETACH DATABASE idx", []);
        result
    }

    /// Deletes every entry (any model) whose text hash is not in
    /// `referenced` (the hashes of the index's windows); returns the count.
    /// Streams keys without buffering kept rows and bumps the vector revision
    /// only when rows were actually deleted.
    pub fn prune(&mut self, _tx: &WriteTx<'_>, referenced: &HashSet<String>) -> Result<usize> {
        let t = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db)?;
        let mut to_delete: Vec<(String, String)> = Vec::new();
        {
            let mut stmt = t
                .prepare("SELECT model, text_sha256 FROM vectors")
                .map_err(db)?;
            let mut rows = stmt.query([]).map_err(db)?;
            while let Some(r) = rows.next().map_err(db)? {
                let hash_ref = r
                    .get_ref(1)
                    .map_err(db)?
                    .as_str()
                    .map_err(|e| Error::Internal(format!("vectors: {e}")))?;
                if !referenced.contains(hash_ref) {
                    let model: String = r.get(0).map_err(db)?;
                    to_delete.push((model, hash_ref.to_owned()));
                }
            }
        }
        if to_delete.is_empty() {
            return Ok(0);
        }
        let mut removed = 0;
        {
            let mut del = t
                .prepare_cached("DELETE FROM vectors WHERE model = ?1 AND text_sha256 = ?2")
                .map_err(db)?;
            for (model, hash) in &to_delete {
                removed += del.execute(params![model, hash]).map_err(db)?;
            }
        }
        if removed > 0 {
            schema::bump_revision(&t)?;
        }
        t.commit().map_err(db)?;
        Ok(removed)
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
}

/// Little-endian `f32`s.
#[cfg(test)]
fn encode_vector(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_vector_into(v, &mut out);
    out
}

fn encode_vector_into(v: &[f32], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(v.len() * 4);
    for x in v {
        out.extend_from_slice(&x.to_le_bytes());
    }
}

/// Inverse of [`encode_vector`].
#[cfg(test)]
fn decode_vector(b: &[u8]) -> Result<Vec<f32>> {
    if !b.len().is_multiple_of(4) {
        return Err(Error::Schema(format!(
            "vector blob of {} bytes is not a list of f32",
            b.len()
        )));
    }
    Ok(b.as_chunks::<4>()
        .0
        .iter()
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect())
}

/// Scales `v` to unit length (left as is when all zeros).
pub fn normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    }
}

/// Dot product of the stored (unit) blob with the unit query `q`; `None`
/// when the dimensions differ. Uses explicit NEON (aarch64) or AVX2+FMA
/// (x86_64) intrinsics with unaligned loads (no alignment assumptions on the
/// SQLite blob slice) and an 8-lane scalar fallback.
pub(super) fn dot_blob(blob: &[u8], q: &[f32]) -> Option<f32> {
    if blob.len() != q.len() * 4 {
        return None;
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        // SAFETY: NEON is mandatory on aarch64; `blob.len() == q.len() * 4`
        // was verified above and all blob loads use unaligned `vld1q_u8`.
        return Some(unsafe { dot_blob_neon(blob, q) });
    }
    #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma")
        {
            // SAFETY: AVX2+FMA detected at runtime; `blob.len() == q.len() * 4`
            // verified above and all loads are unaligned.
            return Some(unsafe { dot_blob_avx2(blob, q) });
        }
    }
    #[allow(unreachable_code)]
    Some(dot_blob_scalar(blob, q))
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[target_feature(enable = "neon")]
unsafe fn dot_blob_neon(blob: &[u8], q: &[f32]) -> f32 {
    use std::arch::aarch64::{
        vaddq_f32, vaddvq_f32, vdupq_n_f32, vfmaq_f32, vld1q_f32, vld1q_u8, vreinterpretq_f32_u8,
    };

    debug_assert_eq!(blob.len(), q.len() * 4);
    let n = q.len();
    let mut i = 0usize;
    let b_ptr = blob.as_ptr();
    let q_ptr = q.as_ptr();
    let mut a0 = vdupq_n_f32(0.0);
    let mut a1 = vdupq_n_f32(0.0);
    let mut a2 = vdupq_n_f32(0.0);
    let mut a3 = vdupq_n_f32(0.0);
    while i + 16 <= n {
        // SAFETY: `i + 16 <= n` guarantees `blob` has `(i + 16) * 4` bytes and
        // `q` has `i + 16` floats; `vld1q_u8` accepts 1-byte alignment.
        unsafe {
            let b0 = vreinterpretq_f32_u8(vld1q_u8(b_ptr.add(i * 4)));
            let b1 = vreinterpretq_f32_u8(vld1q_u8(b_ptr.add((i + 4) * 4)));
            let b2 = vreinterpretq_f32_u8(vld1q_u8(b_ptr.add((i + 8) * 4)));
            let b3 = vreinterpretq_f32_u8(vld1q_u8(b_ptr.add((i + 12) * 4)));
            a0 = vfmaq_f32(a0, b0, vld1q_f32(q_ptr.add(i)));
            a1 = vfmaq_f32(a1, b1, vld1q_f32(q_ptr.add(i + 4)));
            a2 = vfmaq_f32(a2, b2, vld1q_f32(q_ptr.add(i + 8)));
            a3 = vfmaq_f32(a3, b3, vld1q_f32(q_ptr.add(i + 12)));
        }
        i += 16;
    }
    while i + 4 <= n {
        unsafe {
            let b0 = vreinterpretq_f32_u8(vld1q_u8(b_ptr.add(i * 4)));
            a0 = vfmaq_f32(a0, b0, vld1q_f32(q_ptr.add(i)));
        }
        i += 4;
    }
    let mut sum = vaddvq_f32(vaddq_f32(vaddq_f32(a0, a1), vaddq_f32(a2, a3)));
    let (chunks, _) = blob.as_chunks::<4>();
    while i < n {
        sum += f32::from_le_bytes(chunks[i]) * q[i];
        i += 1;
    }
    sum
}

#[cfg(all(target_arch = "x86_64", target_endian = "little"))]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_blob_avx2(blob: &[u8], q: &[f32]) -> f32 {
    use std::arch::x86_64::{
        _mm_add_ps, _mm_add_ss, _mm_cvtss_f32, _mm_movehl_ps, _mm_shuffle_ps, _mm256_add_ps,
        _mm256_castps256_ps128, _mm256_extractf128_ps, _mm256_fmadd_ps, _mm256_loadu_ps,
        _mm256_setzero_ps,
    };

    debug_assert_eq!(blob.len(), q.len() * 4);
    let n = q.len();
    let mut i = 0usize;
    let b_ptr = blob.as_ptr();
    let q_ptr = q.as_ptr();
    let mut a0 = _mm256_setzero_ps();
    let mut a1 = _mm256_setzero_ps();
    let mut a2 = _mm256_setzero_ps();
    let mut a3 = _mm256_setzero_ps();
    while i + 32 <= n {
        unsafe {
            let b0 = _mm256_loadu_ps(b_ptr.add(i * 4).cast::<f32>());
            let b1 = _mm256_loadu_ps(b_ptr.add((i + 8) * 4).cast::<f32>());
            let b2 = _mm256_loadu_ps(b_ptr.add((i + 16) * 4).cast::<f32>());
            let b3 = _mm256_loadu_ps(b_ptr.add((i + 24) * 4).cast::<f32>());
            a0 = _mm256_fmadd_ps(b0, _mm256_loadu_ps(q_ptr.add(i)), a0);
            a1 = _mm256_fmadd_ps(b1, _mm256_loadu_ps(q_ptr.add(i + 8)), a1);
            a2 = _mm256_fmadd_ps(b2, _mm256_loadu_ps(q_ptr.add(i + 16)), a2);
            a3 = _mm256_fmadd_ps(b3, _mm256_loadu_ps(q_ptr.add(i + 24)), a3);
        }
        i += 32;
    }
    while i + 8 <= n {
        unsafe {
            let b0 = _mm256_loadu_ps(b_ptr.add(i * 4).cast::<f32>());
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
    let (chunks, _) = blob.as_chunks::<4>();
    while i < n {
        sum += f32::from_le_bytes(chunks[i]) * q[i];
        i += 1;
    }
    sum
}

#[allow(dead_code)]
fn dot_blob_scalar(blob: &[u8], q: &[f32]) -> f32 {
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
    for b in path.to_string_lossy().bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            uri.push(char::from(b));
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri.push_str("?mode=ro");
    uri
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
        let version: Option<String> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if version.as_deref() != Some(expected_version.as_str()) {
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
    let version: Option<String> = t
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if version.as_deref() != Some(expected_version.as_str()) {
        t.execute_batch("DROP TABLE vectors")?;
        t.execute_batch(DDL)?;
        t.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('schema_version', ?1)",
            [expected_version],
        )?;
        t.execute("DELETE FROM meta WHERE key IN ('instance', 'revision')", [])?;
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
    fn insert_present_get_and_prune() {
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
        assert_eq!(cache.get("m", "a").unwrap(), Some(vec![0.6, 0.8]));
        assert_eq!(cache.count(None).unwrap(), 3);

        let referenced = HashSet::from(["b".to_owned()]);
        let removed = lib.write(|tx| cache.prune(tx, &referenced)).unwrap();
        assert_eq!(removed, 2);
        assert_eq!(cache.count(Some("m")).unwrap(), 1);
        assert_eq!(cache.get("other", "a").unwrap(), None);

        let err = lib
            .write(|tx| cache.insert(tx, "m", &[("x".into(), vec![f32::NAN])]))
            .unwrap_err();
        assert_eq!(err.code(), "inference");
        // The failed batch left nothing behind.
        assert_eq!(cache.count(Some("m")).unwrap(), 1);
        drop(cache);
        // Survives reopening.
        assert_eq!(
            VectorCache::open(lib.root()).unwrap().count(None).unwrap(),
            1
        );
    }

    #[test]
    fn uri_escapes_special_characters() {
        assert_eq!(
            readonly_uri(Path::new("/a b/c?#%.sqlite")),
            "file:/a%20b/c%3F%23%25.sqlite?mode=ro"
        );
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
        let kept_hash = idx.text_hashes().unwrap().into_iter().next().unwrap();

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
    fn non_utf8_library_path_falls_back_cleanly_for_rebuild_and_prune() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;

        let tmp = tempfile::tempdir().unwrap();
        // Verify prune_against_index rejects non-UTF-8 paths explicitly so
        // Index::rebuild and Index::prune_vectors take the hash-set fallback.
        let lib_utf8 = Library::open(tmp.path().join("utf8")).unwrap();
        let mut cache = VectorCache::open(lib_utf8.root()).unwrap();
        let bad = tmp.path().join(OsStr::from_bytes(b"idx-\xff.sqlite"));
        let err = lib_utf8
            .write(|tx| cache.prune_against_index(tx, &bad))
            .unwrap_err();
        assert_eq!(err.code(), "invalid_input");

        // On Unix filesystems that allow non-UTF-8 paths (e.g. Linux ext4/tmpfs),
        // also exercise full Index::rebuild and Index::prune_vectors end-to-end.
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
        let kept_hash = idx.text_hashes().unwrap().into_iter().next().unwrap();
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
            let expected: f64 = a
                .iter()
                .zip(&b)
                .map(|(&x, &y)| f64::from(x) * f64::from(y))
                .sum();
            let raw = encode_vector(&a);
            for pad in 0..4 {
                let mut padded = vec![0xAAu8; pad];
                padded.extend_from_slice(&raw);
                let slice = &padded[pad..];
                let got = dot_blob(slice, &b).expect("matching len");
                assert!(
                    (f64::from(got) - expected).abs() < 1e-4,
                    "dim={dim} pad={pad}: got {got} vs {expected}"
                );
            }
            assert_eq!(dot_blob(&raw, &vec![0.0; dim + 1]), None);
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
            [CACHE_SCHEMA_VERSION.to_string()],
        )
        .unwrap();
        let blob = encode_vector(&vec![0.5f32; 1024]);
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
    }
}
