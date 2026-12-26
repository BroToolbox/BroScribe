//! Download sources live separately from publishable files. All paths come
//! from the slot in the registry, never from a network or checkpoint field.
//! The existing staging inventory owns even an interrupted checkpoint write.
use super::{Stop, Stopping};
use crate::registry::{ModelEntry, ModelFile};
use broscribe_core::cleanup::{FileIdentity, FileVersion, PinnedDirectory};
use broscribe_core::fsutil::{json_bytes, sync_file, sync_file_data};
use broscribe_core::schema::hex;
use broscribe_core::{Error, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufWriter, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

pub(super) const DIR: &str = ".resume";
pub(super) const INTERVAL: u64 = 4 * 1024 * 1024;

pub(super) fn inventory(entry: &ModelEntry) -> Vec<String> {
    (0..entry.files.len())
        .flat_map(|slot| ["part", "json", "next"].map(move |ext| format!("{DIR}/{slot}.{ext}")))
        .collect()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    revision: String,
    slot: usize,
    file: FileIdentity,
    offset: u64,
    prefix: String,
    etag: Option<String>,
}

pub(super) struct Source<'a> {
    pub pin: &'a ModelFile,
    dir: &'a PinnedDirectory,
    pub path: PathBuf,
    slot: usize,
    revision: &'a str,
}

pub(super) struct Prefix {
    pub file: File,
    pub hasher: Sha256,
    pub offset: u64,
    pub etag: Option<String>,
}

/// Bind the ordered pins, original source URLs and model ID together. Neither
/// a signed query nor a redirect target belongs in the on-disk inventory.
pub(super) fn revision(entry: &ModelEntry) -> String {
    let mut hash = Sha256::new();
    hash.update(b"broscribe-model-resume-v1");
    hash.update(serde_json::to_vec(&(&entry.id, &entry.files)).expect("serializable model pins"));
    hex(&hash.finalize())
}

// Keep a conservative subset of strong, quoted entity tags on disk. Check
// again on read before using a local value as an HTTP header.
pub(super) fn persistable(tag: &str) -> bool {
    (3..=512).contains(&tag.len())
        && tag.starts_with('"')
        && tag.ends_with('"')
        && !tag.contains("://")
        && tag.as_bytes()[1..tag.len() - 1]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+=/:".contains(b))
}

impl<'a> Source<'a> {
    pub fn new(
        dir: &'a PinnedDirectory,
        partial: &Path,
        revision: &'a str,
        slot: usize,
        pin: &'a ModelFile,
    ) -> Self {
        Self {
            pin,
            dir,
            slot,
            revision,
            path: partial.join(DIR).join(format!("{slot}.part")),
        }
    }

    pub fn create(&self) -> Result<BufWriter<File>> {
        self.dir
            .create(&self.path)
            .map(BufWriter::new)
            .map_err(|e| Error::io_at(&self.path, e))
    }

    pub fn clear(&self) -> Result<()> {
        for ext in ["json", "next", "part"] {
            let path = self.path.with_extension(ext);
            self.dir.remove(&path).map_err(|e| Error::io_at(&path, e))?;
        }
        Ok(())
    }

    /// Sync the bytes first. A crash before the rename leaves the last
    /// checkpoint usable and any extra bytes outside its verified prefix.
    pub fn save(
        &self,
        writer: &mut BufWriter<File>,
        hasher: &Sha256,
        offset: u64,
        etag: Option<&str>,
    ) -> Result<()> {
        let etag = etag.filter(|tag| persistable(tag));
        if offset < self.pin.bytes && (offset == 0 || etag.is_none()) {
            return Ok(());
        }
        let path = &self.path;
        writer
            .flush()
            .and_then(|()| sync_file_data(writer.get_ref()))
            .map_err(|e| Error::io_at(path, e))?;
        let file = FileIdentity::from_file(writer.get_ref()).map_err(|e| Error::io_at(path, e))?;
        let record = Checkpoint {
            revision: self.revision.to_owned(),
            slot: self.slot,
            file,
            offset,
            prefix: hex(&hasher.clone().finalize()),
            etag: etag.map(str::to_owned),
        };
        let next = path.with_extension("next");
        let bytes = json_bytes(&next, &record)?;
        let io = |e| Error::io_at(&next, e);
        let mut out = self.dir.create(&next).map_err(io)?;
        out.write_all(&bytes)
            .and_then(|()| sync_file(&out))
            .map_err(io)?;
        self.dir
            .replace(&out, &next, &path.with_extension("json"))
            .map_err(io)
    }

    fn candidate(&self, writable: bool) -> Result<Option<(File, u64, Checkpoint)>> {
        let path = &self.path;
        let io = |e| Error::io_at(path, e);
        let container = self.dir.check().map_err(io)?;
        let file = match broscribe_platform::open_regular_nofollow(
            File::options().read(true).write(writable),
            path,
        ) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io(e)),
        };
        let Some(id) = FileIdentity::from_single_link(&file).map_err(io)? else {
            return Ok(None);
        };
        let len = file.metadata().map_err(io)?.len();
        let marker = path.with_extension("json");
        let checkpoint = super::read_marker::<Checkpoint>(&marker).filter(|c| {
            let total = self.pin.bytes;
            c.revision == self.revision
                && c.slot == self.slot
                && c.offset <= len
                && len <= total
                && id.matches_persisted(c.file, container)
                && if c.offset == total {
                    c.prefix.eq_ignore_ascii_case(&self.pin.sha256)
                } else {
                    c.offset > 0 && c.etag.as_deref().is_some_and(persistable)
                }
        });
        Ok(checkpoint.map(|c| (file, len, c)))
    }

    pub fn restore(&self, stop: Stop<'_>, buf: &mut [u8]) -> Result<Option<Prefix>> {
        let path = &self.path;
        let Some((mut file, len, record)) = self.candidate(true)? else {
            return Ok(None);
        };
        let offset = record.offset;
        let io = |e| Error::io_at(path, e);
        let before = FileVersion::from_file(&file).map_err(io)?;
        let mut input = Stopping {
            inner: (&mut file).take(offset),
            stop,
        };
        let mut hasher = Sha256::new();
        loop {
            match input.read(buf) {
                Ok(0) => break,
                Ok(n) => hasher.update(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(io(e)),
            }
        }
        if input.inner.limit() != 0
            || hex(&hasher.clone().finalize()) != record.prefix
            || before != FileVersion::from_file(&file).map_err(io)?
        {
            return Ok(None);
        }
        if len != offset {
            self.dir.check().map_err(io)?;
            file.set_len(offset).map_err(io)?;
        }
        Ok(Some(Prefix {
            file,
            hasher,
            offset,
            etag: record.etag,
        }))
    }
}

impl crate::ModelStore {
    /// Estimated (checkpointed bytes, occupied bytes). Restore truncates any
    /// tail beyond the checkpoint. Only the locked pull can authorize reuse.
    pub fn resume_bytes(&self, entry: &ModelEntry) -> (u64, u64) {
        let Ok(dir) = self.model_dir(&entry.id) else {
            return (0, 0);
        };
        let partial = dir.join(super::PARTIAL_DIR);
        for path in [self.root(), &dir] {
            if !fs::symlink_metadata(path)
                .is_ok_and(|m| m.is_dir() && !broscribe_platform::release_layout::is_reparse(&m))
            {
                return (0, 0);
            }
        }
        let Ok(Some(inventory)) = broscribe_platform::profile_cleanup::staging_record(&dir) else {
            return (0, 0);
        };
        let Ok(staging) = PinnedDirectory::open(&partial) else {
            return (0, 0);
        };
        // Disk credit follows the old inventory, including staged files,
        // legacy archives and slots that no longer exist in this revision.
        // Only a valid checkpoint for a current slot earns network credit.
        let mut seen = std::collections::HashSet::new();
        let total = entry.total_bytes();
        let occupied = inventory
            .files
            .iter()
            .chain(&inventory.sources)
            .filter(|name| {
                if let Some(leaf) = name.strip_prefix(".resume/") {
                    return leaf
                        .strip_suffix(".part")
                        .is_some_and(|s| s.parse::<usize>().is_ok());
                }
                super::safe_model_path(name)
                    && !super::reserved_staging_name(name.split('/').next().unwrap())
            })
            .filter_map(|name| staging.single_link_file(Path::new(name)))
            .filter(|(id, _)| seen.insert(*id))
            .fold(0u64, |sum, (_, len)| sum.saturating_add(len))
            .min(total);
        let Ok(downloads) = PinnedDirectory::open(&partial.join(DIR)) else {
            return (0, occupied);
        };
        let revision = revision(entry);
        let saved = entry
            .files
            .iter()
            .enumerate()
            .filter_map(|(slot, pin)| {
                if !["part", "json"]
                    .iter()
                    .all(|ext| inventory.sources.contains(&format!("{DIR}/{slot}.{ext}")))
                {
                    return None;
                }
                let source = Source::new(&downloads, &partial, &revision, slot, pin);
                let (_, _, checkpoint) = source.candidate(false).ok()??;
                Some(checkpoint.offset)
            })
            .sum();
        (saved, occupied)
    }
}
