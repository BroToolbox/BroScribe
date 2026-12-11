//! Profile-local dictation history. The OS lock in this store is a leaf:
//! code holding it never acquires a library or config lock.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use unicode_normalization::char::is_combining_mark;

use crate::cleanup::StoreRoot;
use crate::dictation_config::{DictationAudioRetention, validate_history_max};
use crate::{Error, Result, fsutil};

const RECENTS: &str = "recents.json";
const AUDIO: &str = "audio";
const PRIVATE_FILE_MODE: u32 = 0o600;
pub const MAX_TEXT_BYTES: usize = 64 * 1024;

/// A dictation ID consists of `d-` followed by 16 lowercase hex digits.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DictationId(String);

impl DictationId {
    pub fn generate() -> Self {
        Self(format!("d-{:016x}", rand::random::<u64>()))
    }

    pub fn parse(id: &str) -> Result<Self> {
        if id.strip_prefix("d-").is_some_and(|hex| {
            hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        }) {
            Ok(Self(id.into()))
        } else {
            Err(Error::InvalidInput(
                "Expected a dictation ID with d- and 16 lowercase hex digits".into(),
            ))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn audio_name(&self) -> String {
        format!("{self}.wav")
    }
}

impl TryFrom<String> for DictationId {
    type Error = Error;

    fn try_from(id: String) -> Result<Self> {
        Self::parse(&id)
    }
}

impl From<DictationId> for String {
    fn from(id: DictationId) -> Self {
        id.0
    }
}

impl fmt::Display for DictationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DictationDeliveryRecord {
    Pasted,
    Copied { reason: Option<String> },
    SavedOnly { reason: Option<String> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictationEntry {
    pub schema_version: u32,
    pub id: DictationId,
    pub created_at: DateTime<FixedOffset>,
    pub target_app: Option<String>,
    pub text: String,
    pub original_text: Option<String>,
    pub source_language: Option<String>,
    pub target_language: Option<String>,
    pub ai_rewritten: bool,
    pub audio_file: Option<String>,
    pub audio_expires_at: Option<DateTime<FixedOffset>>,
    pub outcome: DictationDeliveryRecord,
}

impl DictationEntry {
    pub const SCHEMA_VERSION: u32 = 1;

    fn audio_name(&self) -> Result<Option<&str>> {
        if let Some(name) = self.audio_file.as_deref()
            && name != self.id.audio_name()
        {
            return Err(Error::InvalidInput(
                "Dictation audio filename must match the entry ID".into(),
            ));
        }
        Ok(self.audio_file.as_deref())
    }

    fn validate(&self) -> Result<()> {
        if self.schema_version != Self::SCHEMA_VERSION {
            return Err(Error::Schema(format!(
                "Unsupported dictation schema version {}",
                self.schema_version
            )));
        }
        if self.text.len() > MAX_TEXT_BYTES
            || self
                .original_text
                .as_ref()
                .is_some_and(|s| s.len() > MAX_TEXT_BYTES)
        {
            return Err(Error::InvalidInput(format!(
                "Dictation text must be at most {MAX_TEXT_BYTES} bytes"
            )));
        }
        self.audio_name()?;
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct DictationStore {
    root: PathBuf,
}

impl DictationStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            root: data_dir.join("dictation"),
        }
    }

    /// Read the atomically published snapshot without creating any files.
    pub fn list(&self) -> Result<Vec<DictationEntry>> {
        if !self.root_exists()? {
            return Ok(Vec::new());
        }
        let path = self.root.join(RECENTS);
        let Some(file) = open_regular(&path, OpenOptions::new().read(true))? else {
            return Ok(Vec::new());
        };
        let mut entries: Vec<DictationEntry> = serde_json::from_reader(io::BufReader::new(file))
            .map_err(|error| Error::Schema(format!("{}: {error}", path.display())))?;
        let mut ids = HashSet::new();
        for entry in &entries {
            entry.validate()?;
            if !ids.insert(&entry.id) {
                return Err(Error::Schema("Duplicate dictation ID in Recents".into()));
            }
        }
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.created_at));
        Ok(entries)
    }

    pub fn get(&self, id: &DictationId) -> Result<Option<DictationEntry>> {
        Ok(self.list()?.into_iter().find(|entry| &entry.id == id))
    }

    /// Return a checked path if the named audio file still exists.
    pub fn audio_path(&self, entry: &DictationEntry) -> Result<Option<PathBuf>> {
        let Some(name) = entry.audio_name()? else {
            return Ok(None);
        };
        let dir = self.root.join(AUDIO);
        if !self.root_exists()? || !check_path(&dir, fs::Metadata::is_dir)? {
            return Ok(None);
        }
        let path = dir.join(name);
        Ok(check_path(&path, fs::Metadata::is_file)?.then_some(path))
    }

    pub fn append(
        &self,
        mut entry: DictationEntry,
        wav_bytes: Option<&[u8]>,
        history_max: u16,
        keep_audio: DictationAudioRetention,
        now: DateTime<FixedOffset>,
    ) -> Result<DictationEntry> {
        validate_history_max(history_max)?;
        entry.validate()?;
        // The store owns the audio metadata; it never adopts a caller's filename.
        entry.audio_file = None;
        entry.audio_expires_at = None;

        let _lock = self.lock()?;
        let mut entries = self.list()?;
        if entries.iter().any(|saved| saved.id == entry.id) {
            return Err(Error::AlreadyExists(entry.id.to_string()));
        }
        entries.insert(0, entry.clone());
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.created_at));
        self.apply_retention(&mut entries, now, history_max, keep_audio)?;

        let mut audio_to_write = None;
        if let Some(saved) = entries.iter_mut().find(|saved| saved.id == entry.id)
            && let Some(wav) = wav_bytes
            && let Some(expiry) = retention_expiry(entry.created_at, keep_audio)?
            && expiry > now
        {
            let name = entry.id.audio_name();
            audio_to_write = Some((self.root.join(AUDIO).join(&name), wav));
            entry.audio_file = Some(name);
            entry.audio_expires_at = Some(expiry);
            saved.audio_file.clone_from(&entry.audio_file);
            saved.audio_expires_at = entry.audio_expires_at;
        }

        let cleanup = self.sweep_files(&entries)?;
        if let Some((path, wav)) = audio_to_write {
            create_private_dir(&self.root.join(AUDIO))?;
            write_private(&path, wav)?;
        }
        self.save(&entries)?;
        self.delete_files(cleanup)?;
        Ok(entry)
    }

    pub fn remove(&self, id: &DictationId) -> Result<bool> {
        if !self.root_exists()? {
            return Ok(false);
        }
        let _lock = self.lock()?;
        let mut entries = self.list()?;
        let before = entries.len();
        entries.retain(|entry| &entry.id != id);
        let removed = entries.len() != before;
        let name = id.audio_name();
        let audio = self.audio_files(|candidate| candidate == OsStr::new(&name))?;
        if removed {
            self.save(&entries)?;
        }
        self.delete_files(audio)?;
        Ok(removed)
    }

    pub fn clear(&self) -> Result<usize> {
        if !self.root_exists()? {
            return Ok(0);
        }
        let _lock = self.lock()?;
        let count = self.list()?.len();
        let mut cleanup = self.audio_files(|_| true)?;
        cleanup.extend(self.recents_temps()?);
        if count != 0 {
            self.save(&[])?;
        }
        self.delete_files(cleanup)?;
        Ok(count)
    }

    /// Apply the current policy and return the number of audio and temporary files removed.
    pub fn sweep(
        &self,
        now: DateTime<FixedOffset>,
        history_max: u16,
        keep_audio: DictationAudioRetention,
    ) -> Result<usize> {
        validate_history_max(history_max)?;
        if !self.root_exists()? {
            return Ok(0);
        }
        let _lock = self.lock()?;
        let mut entries = self.list()?;
        let changed = self.apply_retention(&mut entries, now, history_max, keep_audio)?;
        let cleanup = self.sweep_files(&entries)?;
        if changed {
            self.save(&entries)?;
        }
        self.delete_files(cleanup)
    }

    fn apply_retention(
        &self,
        entries: &mut Vec<DictationEntry>,
        now: DateTime<FixedOffset>,
        history_max: u16,
        keep_audio: DictationAudioRetention,
    ) -> Result<bool> {
        let mut changed = entries.len() > usize::from(history_max);
        entries.truncate(history_max.into());
        for entry in entries {
            let (expiry, has_audio) = if entry.audio_file.is_some() {
                let policy_expiry = retention_expiry(entry.created_at, keep_audio)?;
                let expiry = policy_expiry
                    .zip(entry.audio_expires_at)
                    .map(|(policy, saved)| policy.min(saved))
                    .filter(|expiry| *expiry > now);
                let has_audio = self.audio_path(entry)?.is_some() && expiry.is_some();
                (expiry.filter(|_| has_audio), has_audio)
            } else {
                (None, false)
            };
            changed |=
                entry.audio_expires_at != expiry || (entry.audio_file.is_some() && !has_audio);
            entry.audio_expires_at = expiry;
            if !has_audio {
                entry.audio_file = None;
            }
        }
        Ok(changed)
    }

    fn root_exists(&self) -> Result<bool> {
        let data = self.root.parent().expect("dictation root has a parent");
        let data = if data.as_os_str().is_empty() {
            Path::new(".")
        } else {
            data
        };
        Ok(
            check_path(data, fs::Metadata::is_dir)?
                && check_path(&self.root, fs::Metadata::is_dir)?,
        )
    }

    fn lock(&self) -> Result<File> {
        if !self.root_exists()? {
            if let Some(data) = self.root.parent().filter(|p| !p.as_os_str().is_empty()) {
                fsutil::create_dir_durable(data)?;
            }
            create_private_dir(&self.root)?;
        }
        let path = self.root.join(".lock");
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(PRIVATE_FILE_MODE);
        }
        let file = open_regular(&path, &mut options)?
            .ok_or_else(|| Error::NotFound(path.display().to_string()))?;
        file.lock().map_err(|error| Error::io_at(&path, error))?;
        Ok(file)
    }

    fn save(&self, entries: &[DictationEntry]) -> Result<()> {
        let path = self.root.join(RECENTS);
        write_private(&path, &fsutil::json_bytes(&path, entries)?)
    }

    fn recents_temps(&self) -> Result<Vec<PathBuf>> {
        // Every writer holds the same lock, so recognized temps are abandoned.
        matching_files(&self.root, |name| {
            name.to_str()
                .and_then(fsutil::atomic_temp_target)
                .is_some_and(|(target, _)| target == RECENTS)
        })
    }

    fn audio_files(&self, matches: impl Fn(&OsStr) -> bool) -> Result<Vec<PathBuf>> {
        matching_files(&self.root.join(AUDIO), matches)
    }

    fn sweep_files(&self, entries: &[DictationEntry]) -> Result<Vec<PathBuf>> {
        let kept: HashSet<_> = entries
            .iter()
            .filter_map(|e| e.audio_file.as_deref())
            .collect();
        let is_audio = |name: &str| {
            name.strip_suffix(".wav")
                .is_some_and(|id| DictationId::parse(id).is_ok())
        };
        let mut cleanup = self.audio_files(|name| {
            name.to_str().is_some_and(|name| {
                (is_audio(name) && !kept.contains(name))
                    || fsutil::atomic_temp_target(name).is_some_and(|(target, _)| is_audio(target))
            })
        })?;
        cleanup.extend(self.recents_temps()?);
        Ok(cleanup)
    }

    fn delete_files(&self, paths: Vec<PathBuf>) -> Result<usize> {
        // The snapshot is already published. A failed or interrupted unlink
        // leaves an orphan the next sweep can retry.
        if paths.is_empty() {
            return Ok(0);
        }
        let root = std::path::absolute(&self.root).map_err(|e| Error::io_at(&self.root, e))?;
        let data_dir = root.parent().expect("dictation root has a parent");
        let Some(store) = StoreRoot::open(data_dir)? else {
            return Ok(0);
        };
        let mut removed = 0;
        for path in paths {
            let absolute = root.join(path.strip_prefix(&self.root).expect("file is in dictation"));
            removed += usize::from(store.remove_regular_file(&absolute)?);
        }
        Ok(removed)
    }
}

fn retention_expiry(
    created_at: DateTime<FixedOffset>,
    keep_audio: DictationAudioRetention,
) -> Result<Option<DateTime<FixedOffset>>> {
    keep_audio
        .duration()
        .map(|duration| {
            created_at.checked_add_signed(duration).ok_or_else(|| {
                Error::InvalidInput("Dictation audio expiration is out of range".into())
            })
        })
        .transpose()
}

fn create_private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => fsutil::sync_dir(path.parent().expect("private directory has a parent")),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            check_path(path, fs::Metadata::is_dir)?;
            Ok(())
        }
        Err(error) => Err(Error::io_at(path, error)),
    }
}

fn matches_kind(meta: &fs::Metadata, accepts: fn(&fs::Metadata) -> bool) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if meta.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    !meta.is_symlink() && accepts(meta)
}

fn check_path(path: &Path, accepts: fn(&fs::Metadata) -> bool) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if matches_kind(&meta, accepts) => Ok(true),
        Ok(_) => Err(Error::InvalidInput(format!(
            "Unexpected file type at {}",
            path.display()
        ))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(Error::io_at(path, error)),
    }
}

fn open_regular(path: &Path, options: &mut OpenOptions) -> Result<Option<File>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io_at(path, error)),
    };
    let meta = file.metadata().map_err(|error| Error::io_at(path, error))?;
    if !matches_kind(&meta, fs::Metadata::is_file) {
        return Err(Error::InvalidInput(format!(
            "Expected a regular file at {}",
            path.display()
        )));
    }
    Ok(Some(file))
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    check_path(path, fs::Metadata::is_file)?;
    fsutil::write_atomic_checked_with_mode(path, bytes, Some(PRIVATE_FILE_MODE), || {
        check_path(path, fs::Metadata::is_file)
    })
}

fn matching_files(dir: &Path, matches: impl Fn(&OsStr) -> bool) -> Result<Vec<PathBuf>> {
    if !check_path(dir, fs::Metadata::is_dir)? {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir).map_err(|error| Error::io_at(dir, error))? {
        let entry = entry.map_err(|error| Error::io_at(dir, error))?;
        let path = entry.path();
        if matches(&entry.file_name()) && check_path(&path, fs::Metadata::is_file)? {
            paths.push(path);
        }
    }
    Ok(paths)
}

/// Remove unambiguous spoken fillers and immediate single-word stutters.
pub fn clean_dictation_text(text: &str, language: Option<&str>) -> String {
    let language = language
        .and_then(|tag| tag.split('-').next())
        .map(str::to_ascii_lowercase);
    let is_word = |c: char| c.is_alphanumeric() || is_combining_mark(c);
    let mut cleaned = String::with_capacity(text.len());
    let mut previous = None;
    let mut capitalize = true;

    for chunk in text.split_whitespace() {
        let rest = chunk.trim_start_matches(|c| !is_word(c));
        let word = rest.trim_end_matches(|c| !is_word(c));
        let prefix = &chunk[..chunk.len() - rest.len()];
        let suffix = &rest[word.len()..];
        let lower = word.to_lowercase();
        let filler = match language.as_deref() {
            Some("en") => matches!(lower.as_str(), "uh" | "um" | "erm" | "hmm"),
            Some("pt") => {
                matches!(lower.as_str(), "hum" | "ãh")
                    || (lower == "é" && (suffix.starts_with("...") || suffix.starts_with('…')))
            }
            Some("fr") => matches!(lower.as_str(), "euh" | "hum"),
            _ => matches!(lower.as_str(), "uh" | "um" | "erm" | "euh" | "hum" | "ãh"),
        };
        if filler && prefix.is_empty() {
            continue;
        }

        let single_word =
            !word.is_empty() && word.chars().all(is_word) && !word.chars().any(char::is_numeric);
        if single_word && prefix.is_empty() && previous.as_ref() == Some(&lower) {
            cleaned.push_str(suffix);
        } else {
            if !cleaned.is_empty()
                && !chunk.starts_with([',', '.', '!', '?', ':', ';', ')', ']', '}', '”', '»', '…'])
                && !cleaned.ends_with(['(', '[', '{', '“', '«'])
            {
                cleaned.push(' ');
            }
            cleaned.push_str(prefix);
            if capitalize && let Some(first) = word.chars().next() {
                cleaned.extend(first.to_uppercase());
                cleaned.push_str(&word[first.len_utf8()..]);
            } else {
                cleaned.push_str(word);
            }
            cleaned.push_str(suffix);
        }
        if !word.is_empty() {
            capitalize = false;
        }
        let end = cleaned.trim_end_matches(['"', '\'', ')', ']', '}', '”', '’', '»']);
        if end.ends_with(['!', '?']) || (end.ends_with('.') && !end.ends_with("...")) {
            capitalize = true;
        }
        previous = (single_word && prefix.is_empty() && suffix.is_empty()).then_some(lower);
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn now() -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-01T12:00:00+01:00").unwrap()
    }

    fn entry(created_at: DateTime<FixedOffset>) -> DictationEntry {
        DictationEntry {
            schema_version: DictationEntry::SCHEMA_VERSION,
            id: DictationId::generate(),
            created_at,
            target_app: None,
            text: "Synthetic test.".into(),
            original_text: None,
            source_language: Some("en".into()),
            target_language: None,
            ai_rewritten: false,
            audio_file: None,
            audio_expires_at: None,
            outcome: DictationDeliveryRecord::Pasted,
        }
    }

    #[test]
    fn empty_store_reads_without_creating_files_and_ids_are_strict() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        assert!(store.list().unwrap().is_empty());
        assert_eq!(store.clear().unwrap(), 0);
        assert_eq!(
            store
                .sweep(now(), 10, DictationAudioRetention::Never)
                .unwrap(),
            0
        );
        assert!(!store.root.exists());

        let id = DictationId::generate();
        assert_eq!(DictationId::parse(id.as_str()).unwrap(), id);
        for bad in [
            "../d-0123456789abcdef",
            "d-0123456789ABCDEf",
            "d-0123456789abcdeg",
            "d-01234",
            "d-0123456789abcdef/",
        ] {
            assert!(DictationId::parse(bad).is_err(), "{bad}");
        }
        assert!(serde_json::from_str::<DictationId>(r#""d-0123456789ABCDEf""#).is_err());
    }

    #[test]
    fn append_caps_recents_and_sweep_tightens_retention_from_creation() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let now = now();
        let mut saved = Vec::new();
        for minute in 0..6 {
            let created = now + Duration::minutes(minute);
            saved.push(
                store
                    .append(
                        entry(created),
                        Some(b"synthetic audio"),
                        5,
                        DictationAudioRetention::Weeks2,
                        created,
                    )
                    .unwrap(),
            );
        }
        let entries = store.list().unwrap();
        assert_eq!(
            entries,
            saved[1..].iter().rev().cloned().collect::<Vec<_>>()
        );
        assert!(store.audio_path(&saved[0]).unwrap().is_none());
        assert_eq!(store.get(&saved[3].id).unwrap(), Some(saved[3].clone()));

        let three_days = now + Duration::days(3);
        assert_eq!(
            store
                .sweep(three_days, 5, DictationAudioRetention::Days3)
                .unwrap(),
            0
        );
        let newest = store.get(&saved[5].id).unwrap().unwrap();
        assert_eq!(
            newest.audio_expires_at,
            Some(three_days + Duration::minutes(5))
        );
        assert_eq!(
            store
                .sweep(
                    three_days + Duration::minutes(5),
                    5,
                    DictationAudioRetention::Weeks2
                )
                .unwrap(),
            5
        );
        assert!(store.list().unwrap().iter().all(|e| e.audio_file.is_none()));
    }

    #[test]
    fn sweep_trims_and_removes_orphans_and_temps_and_never_clears_audio() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let now = now();
        let mut saved = Vec::new();
        for _ in 0..6 {
            saved.push(
                store
                    .append(
                        entry(now),
                        Some(b"synthetic audio"),
                        10,
                        DictationAudioRetention::Days3,
                        now,
                    )
                    .unwrap(),
            );
        }
        let orphan = store
            .root
            .join(AUDIO)
            .join(DictationId::generate().audio_name());
        fs::write(&orphan, b"test").unwrap();
        let audio_temp = store
            .root
            .join(AUDIO)
            .join(".d-0123456789abcdef.wav.tmp-42-1234abcd");
        let recents_temp = store.root.join(".recents.json.tmp-42-1234abcd");
        fs::write(&audio_temp, b"test").unwrap();
        fs::write(&recents_temp, b"test").unwrap();
        assert_eq!(
            store.sweep(now, 5, DictationAudioRetention::Never).unwrap(),
            9
        );
        assert!(store.get(&saved[0].id).unwrap().is_none());
        assert!(
            store
                .list()
                .unwrap()
                .iter()
                .all(|e| e.audio_file.is_none() && e.audio_expires_at.is_none())
        );
        for path in [orphan, audio_temp, recents_temp] {
            assert!(!path.exists());
        }

        let no_audio = store
            .append(
                entry(now),
                Some(b"synthetic audio"),
                10,
                DictationAudioRetention::Never,
                now,
            )
            .unwrap();
        assert!(no_audio.audio_file.is_none());
        let kept = store
            .append(
                entry(now),
                Some(b"synthetic audio"),
                10,
                DictationAudioRetention::Days3,
                now,
            )
            .unwrap();
        let audio = store.audio_path(&kept).unwrap().unwrap();
        assert!(store.remove(&kept.id).unwrap());
        assert!(!store.remove(&kept.id).unwrap());
        assert!(!audio.exists());
        let stray = store.root.join(AUDIO).join("stray.wav");
        fs::write(&stray, b"test").unwrap();
        assert_eq!(store.clear().unwrap(), 6);
        assert!(!stray.exists());
        assert!(store.list().unwrap().is_empty());
    }

    #[test]
    fn store_rejects_oversized_text_and_mismatched_audio_on_read_and_write() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let mut bad = entry(now());
        bad.original_text = Some("é".repeat(MAX_TEXT_BYTES / 2 + 1));
        assert!(
            store
                .append(bad.clone(), None, 10, DictationAudioRetention::Never, now())
                .is_err()
        );
        bad.original_text = None;
        for name in [
            "../outside.wav".into(),
            DictationId::generate().audio_name(),
        ] {
            bad.audio_file = Some(name);
            assert!(store.audio_path(&bad).is_err());
            assert!(
                store
                    .append(bad.clone(), None, 10, DictationAudioRetention::Never, now())
                    .is_err()
            );
        }

        fs::create_dir(&store.root).unwrap();
        let path = store.root.join(RECENTS);
        fs::write(&path, fsutil::json_bytes(&path, &[bad]).unwrap()).unwrap();
        assert!(store.list().is_err());
    }

    #[test]
    fn concurrent_writers_keep_all_entries_and_reject_duplicate_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let now = now();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    store
                        .append(entry(now), None, 10, DictationAudioRetention::Never, now)
                        .unwrap()
                });
            }
        });
        let saved = store.list().unwrap();
        assert_eq!(saved.len(), 8);
        assert!(
            store
                .append(
                    saved[0].clone(),
                    None,
                    10,
                    DictationAudioRetention::Never,
                    now
                )
                .is_err()
        );
        assert_eq!(store.list().unwrap(), saved);
    }

    #[cfg(unix)]
    #[test]
    fn private_files_and_symlinks_are_handled_at_every_store_level() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let store = DictationStore::new(dir.path());
        let save = || {
            store.append(
                entry(now()),
                Some(b"synthetic audio"),
                10,
                DictationAudioRetention::Days3,
                now(),
            )
        };
        symlink(outside.path(), &store.root).unwrap();
        assert!(store.list().is_err());
        assert!(save().is_err());
        fs::remove_file(&store.root).unwrap();

        let saved = save().unwrap();
        let audio = store.audio_path(&saved).unwrap().unwrap();
        let audio_dir = audio.parent().unwrap();
        let lock = store.root.join(".lock");
        let recents = store.root.join(RECENTS);
        for (path, mode) in [
            (store.root.as_path(), 0o700),
            (audio_dir, 0o700),
            (lock.as_path(), 0o600),
            (recents.as_path(), 0o600),
            (audio.as_path(), 0o600),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                mode
            );
        }

        let foreign = outside.path().join("foreign");
        fs::write(&foreign, b"keep").unwrap();
        for path in [&audio, &recents, &lock] {
            let backup = path.with_extension("backup");
            fs::rename(path, &backup).unwrap();
            symlink(&foreign, path).unwrap();
            assert!(save().is_err());
            fs::remove_file(path).unwrap();
            fs::rename(backup, path).unwrap();
        }
        fs::remove_file(&audio).unwrap();
        fs::remove_dir(audio_dir).unwrap();
        symlink(outside.path(), audio_dir).unwrap();
        assert!(store.audio_path(&saved).is_err());
        assert!(store.clear().is_err());
        assert_eq!(fs::read(&foreign).unwrap(), b"keep");
    }

    #[test]
    fn cleaner_preserves_meaning_and_numbers() {
        for (text, language, expected) in [
            (
                "um, the the answer is uh 3.14, 7 7. well, like this.",
                Some("en"),
                "The answer is 3.14, 7 7. Well, like this.",
            ),
            (
                "hum eu EU sei que é isso. é… sim, ãh é.",
                Some("pt-BR"),
                "Eu sei que é isso. Sim, é.",
            ),
            ("eu é... eu falo. é isso", Some("pt"), "Eu falo. É isso"),
            (
                "euh, je je pense que ben oui ! hum, d’accord.",
                Some("fr-FR"),
                "Je pense que ben oui! D’accord.",
            ),
            ("uh um erm euh hum ãh é isso", None, "É isso"),
            (
                "hmm! well ( this ) works.",
                Some("en"),
                "Well (this) works.",
            ),
            ("  uh, um ", Some("en"), ""),
        ] {
            assert_eq!(clean_dictation_text(text, language), expected, "{text}");
        }
    }
}
