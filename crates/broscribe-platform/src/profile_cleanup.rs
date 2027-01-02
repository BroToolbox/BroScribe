//! Destructive profile cleanup shared by the CLI and the Windows helper.
//! The allowlist uses literal paths, with one ASCII identifier wildcard per
//! component, with separate wildcards for numeric IDs and digests. Installed
//! models supply a file inventory. Manual-upgrade bundles are whole trees.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use broscribe_core::ledger::visual;
use broscribe_core::{Error, Result, activity::CleanupReceipt, paths};
use serde::Deserialize;

use crate::release_layout::is_reparse;

pub const ALLOWLIST: &str = include_str!("profile_cleanup.json");

#[derive(Clone, Deserialize)]
struct Shape {
    files: Vec<String>,
    dirs: Vec<String>,
    trees: Vec<String>,
    #[serde(default)]
    models: Vec<String>,
    #[serde(default)]
    atomic: Vec<String>,
    #[serde(default)]
    meetings: Vec<String>,
    #[serde(skip)]
    literal: bool,
    #[serde(skip)]
    meeting_media: Option<String>,
    #[serde(skip)]
    visual_files: BTreeMap<PathBuf, visual::UninstallFile>,
    #[serde(default)]
    library_root: bool,
    #[serde(default)]
    profile_storage: Option<String>,
}

static SHAPES: std::sync::LazyLock<BTreeMap<String, Shape>> = std::sync::LazyLock::new(|| {
    serde_json::from_str(ALLOWLIST).expect("valid profile cleanup shapes")
});

// Each component may have one token. Match the literal prefix and suffix
// separately so case-insensitive paths do not broaden a writer's ID grammar.
const TOKENS: &str = "*#~%@+&!?^=:$;{[]}><()|";

impl Shape {
    /// Apply the existing journal or cache inventory inside a profile's namespace.
    fn profile_relative(&self, key: &str, ignore_case: bool) -> Option<String> {
        let prefix = self.profile_storage.as_deref()?;
        let (head, rest) = key.split_at_checked(prefix.len())?;
        if !matches_literal(head, prefix, ignore_case) {
            return None;
        }
        let (id, rest) = rest.strip_prefix('/')?.split_once('/')?;
        if matches_literal(rest.split('/').next()?, ".profiles", ignore_case) {
            return None;
        }
        matches_path("<", id, ignore_case)
            .then(|| format!("{}{rest}", prefix.strip_suffix(".profiles").unwrap_or("")))
    }
}

fn matches_path(pattern: &str, path: &str, ignore_case: bool) -> bool {
    let equal = |a: &str, b: &str| a == b || (ignore_case && a.eq_ignore_ascii_case(b));
    let mut path = path.split('/');
    pattern.split('/').all(|part| {
        let Some(name) = path.next() else {
            return false;
        };
        let Some((offset, wildcard)) = part.char_indices().find(|(_, ch)| TOKENS.contains(*ch))
        else {
            return equal(part, name);
        };
        let prefix = &part[..offset];
        let suffix = &part[offset + 1..];
        let Some((head, rest)) = name.split_at_checked(prefix.len()) else {
            return false;
        };
        let Some((id, tail)) = rest.split_at_checked(rest.len().saturating_sub(suffix.len()))
        else {
            return false;
        };
        if id.is_empty() || !equal(prefix, head) || !equal(suffix, tail) {
            return false;
        }
        let alnum = || id.bytes().all(|b| b.is_ascii_alphanumeric());
        let digits = || id.bytes().all(|b| b.is_ascii_digit());
        let lower_hex = |text: &str, count| {
            text.len() == count && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        };
        match wildcard {
            '@' => {
                !matches!(id, "." | "..")
                    && id.bytes().all(|b| {
                        b.is_ascii_lowercase()
                            || (ignore_case && b.is_ascii_uppercase())
                            || b.is_ascii_digit()
                            || b"._-".contains(&b)
                    })
            }
            '+' => {
                if ignore_case {
                    broscribe_core::templates::validate_id(&id.to_ascii_lowercase()).is_ok()
                } else {
                    broscribe_core::templates::validate_id(id).is_ok()
                }
            }
            '&' => bench_set(id, ignore_case),
            '?' => id.split_once('.').is_some_and(|(sha, token)| {
                sha.len() == 64
                    && token.len() == 32
                    && sha
                        .bytes()
                        .chain(token.bytes())
                        .all(|b| b.is_ascii_hexdigit())
            }),
            '!' => bench_result(id, ignore_case),
            '(' => readable_playback_stem(id),
            ')' => CleanupReceipt::profile_from_stem(id).is_some(),
            '#' => canonical_generation(id),
            '>' => canonical_pid(id),
            '~' => id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            '%' => id
                .bytes()
                .all(|b| b.is_ascii_digit() || b".-TZ".contains(&b.to_ascii_uppercase())),
            '^' => lower_hex(id, 6),
            '=' => digits() && id.parse::<u64>().is_ok_and(|seq| format!("{seq:06}") == id),
            ':' => id.len() <= 8 && alnum(),
            '$' => id.len() == 6 && alnum(),
            '|' => id.len() == 16 && alnum(),
            ';' => id.len() == 4 && digits(),
            '{' => id.len() == 2 && digits(),
            '[' => lower_hex(id, 16),
            '<' => lower_hex(id, 32),
            ']' => id
                .strip_prefix("j-")
                .and_then(|id| id.split_once('-'))
                .is_some_and(|(hex, stamp)| {
                    lower_hex(hex, 16) && stamp.parse::<i64>().is_ok_and(|n| n.to_string() == stamp)
                }),
            '}' => id.split_once('.').is_some_and(|(token, ext)| {
                lower_hex(token, 32)
                    && !ext.is_empty()
                    && ext.bytes().all(|b| b.is_ascii_alphanumeric())
            }),
            _ => id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
        }
    }) && path.next().is_none()
}

/// Recognize a possible recording during uninstall admission, without proving ownership.
pub fn is_journal_chunk(name: &str, ignore_case: bool) -> bool {
    matches_path("=.f32", name, ignore_case)
}

pub fn is_profile_storage_id(name: &str) -> bool {
    matches_path("<", name, false)
}

/// Match the updater's process-specific staging filename.
pub fn is_update_runner_staging(name: &str, ignore_case: bool) -> bool {
    matches_path(".broscribe-update-runner.>.tmp", name, ignore_case)
}

fn canonical_pid(name: &str) -> bool {
    name.parse::<u32>().is_ok_and(|pid| pid.to_string() == name)
}

/// A playback timestamp and hash prefix, with an optional collision slot.
fn readable_playback_stem(stem: &str) -> bool {
    let Some((stamp, rest)) = stem.split_at_checked(16) else {
        return false;
    };
    if !stamp.bytes().enumerate().all(|(index, byte)| {
        if matches!(index, 4 | 7 | 10 | 15) {
            byte == b'-'
        } else {
            byte.is_ascii_digit()
        }
    }) {
        return false;
    }
    let (hash, slot) = rest.split_once('-').unwrap_or((rest, ""));
    hash.len() == 8
        && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
        && (rest.len() == 8
            || slot
                .parse::<u64>()
                .is_ok_and(|n| n >= 2 && n.to_string() == slot))
}

/// The photo cache writer names generation folders with `u64::to_string`.
pub fn canonical_generation(name: &str) -> bool {
    name.parse::<u64>()
        .is_ok_and(|generation| generation.to_string() == name)
}

fn bench_set(id: &str, ignore_case: bool) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id != "results"
        && !(ignore_case && id.eq_ignore_ascii_case("results"))
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

fn bench_result(stem: &str, ignore_case: bool) -> bool {
    let Some(prefix) = stem.get(..16) else {
        return false;
    };
    if prefix.as_bytes()[8].eq_ignore_ascii_case(&b'T')
        && prefix.ends_with('-')
        && prefix.as_bytes()[..8]
            .iter()
            .chain(&prefix.as_bytes()[9..15])
            .all(u8::is_ascii_digit)
    {
        let set = &stem[16..];
        return bench_set(set, ignore_case)
            || set.rsplit_once('-').is_some_and(|(name, n)| {
                bench_set(name, ignore_case)
                    && n.parse::<u32>().is_ok_and(|n| n >= 2)
                    && !n.starts_with(['0', '+'])
            });
    }
    false
}

fn matches_literal(path: &str, literal: &str, ignore_case: bool) -> bool {
    path == literal || (ignore_case && path.eq_ignore_ascii_case(literal))
}

fn atomic_target(key: &str) -> Option<String> {
    let (parent, name) = key.rsplit_once('/').unwrap_or(("", key));
    let (target, _) = broscribe_core::fsutil::atomic_temp_target(name)?;
    Some(if parent.is_empty() {
        target.to_owned()
    } else {
        format!("{parent}/{target}")
    })
}

fn meeting_record(root: &Path) -> Option<broscribe_core::schema::Meeting> {
    let json = root.join(paths::MEETING_JSON);
    if !regular_path(&json, false) {
        return None;
    }
    broscribe_core::fsutil::read_json(&json)
        .and_then(broscribe_core::schema::migrate_meeting)
        .ok()
}

fn markdown_identity(root: &Path) -> bool {
    let md = root.join(paths::MEETING_MD);
    regular_path(&md, false)
        && broscribe_core::render::read_meeting_md_identity(&md).is_ok_and(|id| id.is_some())
}

fn meeting_identity(root: &Path) -> bool {
    meeting_record(root).is_some() || markdown_identity(root)
}

fn meeting_media(meeting: &broscribe_core::schema::Meeting) -> Option<&str> {
    let recording = meeting.recording.as_ref()?;
    if recording.handling == broscribe_core::schema::Handling::Reference {
        return None;
    }
    let name = recording.path.to_str()?;
    let extension = name.strip_prefix("audio.")?;
    (!extension.is_empty() && extension.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        .then_some(name)
}

fn regular_path(path: &Path, dir: bool) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| !is_reparse(&meta) && if dir { meta.is_dir() } else { meta.is_file() })
}

pub fn library_evidence(root: &Path, require_meeting_identity: bool) -> Result<bool> {
    let children = |path: &Path| -> Result<Vec<PathBuf>> {
        std::fs::read_dir(path)
            .map_err(|error| Error::io_at(path, error))?
            .map(|entry| {
                entry
                    .map(|entry| entry.path())
                    .map_err(|error| Error::io_at(path, error))
            })
            .collect()
    };
    let digits = |path: &Path, count| {
        path.file_name().is_some_and(|name| {
            let name = name.as_encoded_bytes();
            name.len() == count && name.iter().all(u8::is_ascii_digit)
        })
    };
    if !regular_path(root, true) {
        return Ok(false);
    }
    let index = root.join(paths::INDEX_DIR);
    if regular_path(&index, true) && regular_path(&root.join(paths::INDEX_DB), false) {
        return Ok(true);
    }
    for year in children(root)?
        .into_iter()
        .filter(|p| digits(p, 4) && regular_path(p, true))
    {
        for month in children(&year)?
            .into_iter()
            .filter(|p| digits(p, 2) && regular_path(p, true))
        {
            if children(&month)?.into_iter().any(|meeting| {
                regular_path(&meeting, true)
                    && if require_meeting_identity {
                        meeting_identity(&meeting)
                    } else {
                        regular_path(&meeting.join(paths::MEETING_JSON), false)
                            || regular_path(&meeting.join(paths::MEETING_MD), false)
                    }
            }) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// A library opened for writing creates these three directories even before
/// its first meeting or index write. Recognize only a wholly empty skeleton.
pub fn empty_library_skeleton(root: &Path) -> Result<bool> {
    use std::io::ErrorKind::NotFound;
    if !regular_path(root, true) {
        return Ok(false);
    }
    let mut entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == NotFound => return Ok(false),
        Err(error) => return Err(Error::io_at(root, error)),
    };
    let mut count = 0;
    for entry in &mut entries {
        let entry = entry.map_err(|error| Error::io_at(root, error))?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).map_err(|error| Error::io_at(&path, error))?;
        if !meta.is_dir()
            || is_reparse(&meta)
            || ![paths::PEOPLE_DIR, paths::QUEUE_DIR, paths::INDEX_DIR]
                .iter()
                .any(|name| entry.file_name() == *name)
            || std::fs::read_dir(&path)
                .map_err(|error| Error::io_at(&path, error))?
                .next()
                .transpose()
                .map_err(|error| Error::io_at(&path, error))?
                .is_some()
        {
            return Ok(false);
        }
        count += 1;
    }
    Ok(count == 3)
}

fn refuse_library(path: &Path) -> Result<()> {
    // Evidence for protecting a possible library can be weaker than the
    // evidence for recursively deleting one on the user's request.
    let library_skeleton = [paths::INDEX_DIR, paths::PEOPLE_DIR, paths::QUEUE_DIR]
        .iter()
        .all(|name| regular_path(&path.join(name), true));
    if library_skeleton || library_evidence(path, false)? {
        return Err(Error::InvalidInput(format!(
            "The removal path contains a BroScribe library at {}. Move it out or remove that library explicitly.",
            path.display()
        )));
    }
    Ok(())
}

fn scan_tree(path: &Path) -> Result<()> {
    refuse_library(path)?;
    for entry in std::fs::read_dir(path).map_err(|error| Error::io_at(path, error))? {
        let entry = entry.map_err(|error| Error::io_at(path, error))?;
        let meta = std::fs::symlink_metadata(entry.path())
            .map_err(|error| Error::io_at(&entry.path(), error))?;
        if meta.is_dir() && !is_reparse(&meta) {
            scan_tree(&entry.path())?;
        }
    }
    Ok(())
}

// Model cleanup uses writer-produced inventories for installed files and
// in-progress pulls. Unknown contents of a legacy .partial stay in place.
pub const MODEL_PARTIAL_RECORD: &str = ".entries.json";

#[derive(Default, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPartialEntries {
    pub id: String,
    /// Staged files that install moves into the model folder.
    pub files: Vec<String>,
    pub dirs: Vec<String>,
    /// Downloads that stay in `.partial`, such as an archive before unpacking.
    #[serde(default)]
    pub sources: Vec<String>,
    /// Top-level entries install has started moving into the model folder,
    /// each saved just before its rename. Only these root names can be
    /// BroScribe's, and only once they have left `.partial`.
    #[serde(default)]
    pub moved: Vec<String>,
}

/// Files the macOS Finder and Windows Explorer write into folders they show.
pub fn is_os_metadata(name: &str) -> bool {
    name == ".DS_Store"
        || name.starts_with("._")
        || name.eq_ignore_ascii_case("desktop.ini")
        || name.eq_ignore_ascii_case("Thumbs.db")
}

impl ModelPartialEntries {
    pub fn save(&self, partial: &Path) -> Result<()> {
        broscribe_core::fsutil::write_json_atomic(&partial.join(MODEL_PARTIAL_RECORD), self)
    }
}

fn read_marker<T: serde::de::DeserializeOwned>(marker: &Path) -> Result<Option<T>> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    let meta = match std::fs::symlink_metadata(marker) {
        Ok(meta) => meta,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => return Err(Error::io_at(marker, error)),
    };
    if !meta.is_file() || is_reparse(&meta) || meta.len() > LIMIT {
        return Ok(None);
    }
    let file = match crate::open_regular_nofollow(std::fs::File::options().read(true), marker) {
        Ok(file) => file,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => return Err(Error::io_at(marker, error)),
    };
    let bytes = match std::io::read_to_string(std::io::Read::take(file, LIMIT + 1)) {
        Ok(bytes) => bytes,
        // Non-UTF-8 content is an invalid/foreign file, not a temporary I/O lock.
        Err(error) if error.kind() == ErrorKind::InvalidData => return Ok(None),
        Err(error) => return Err(Error::io_at(marker, error)),
    };
    if bytes.len() as u64 > LIMIT {
        return Ok(None);
    }
    Ok(serde_json::from_str(&bytes).ok())
}

fn safe(path: &str) -> bool {
    !path
        .split('/')
        .any(|part| matches!(part, "" | "." | "..") || part.contains('\\'))
}

/// The staging record of the model folder `model`, if cleanup accepts it as
/// that model's own.
pub fn staging_record(model: &Path) -> Result<Option<ModelPartialEntries>> {
    let Some(id) = model.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    let partial = model.join(".partial");
    let meta = match std::fs::symlink_metadata(&partial) {
        Ok(meta) => meta,
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => return Err(Error::io_at(&partial, error)),
    };
    if !meta.is_dir() || is_reparse(&meta) {
        return Ok(None);
    }
    model_entries(&partial.join(MODEL_PARTIAL_RECORD), id)
}

fn model_entries(path: &Path, id: &str) -> Result<Option<ModelPartialEntries>> {
    Ok(read_marker::<ModelPartialEntries>(path)?.filter(|record| {
        record.id == id
            && record
                .files
                .iter()
                .chain(&record.dirs)
                .chain(&record.sources)
                .chain(&record.moved)
                .all(|path| safe(path))
    }))
}

#[derive(Deserialize)]
struct VerifiedMarkerRecord {
    id: String,
    files: Vec<VerifiedFileRecord>,
    #[serde(default)]
    sources: Vec<VerifiedSourceRecord>,
}
#[derive(Deserialize)]
struct VerifiedFileRecord {
    path: String,
}
#[derive(Deserialize)]
struct VerifiedSourceRecord {
    file: String,
}

fn verified_marker(root: &Path, id: &str) -> Result<Option<VerifiedMarkerRecord>> {
    Ok(
        read_marker::<VerifiedMarkerRecord>(&root.join(".verified"))?.filter(|record| {
            record.id == id
                && record.files.iter().all(|file| safe(&file.path))
                && record.sources.iter().all(|source| safe(&source.file))
        }),
    )
}

/// Whether `root` is a non-symlink directory carrying a valid `.verified`
/// marker (with at least one listed file) or a valid `.partial/.partial.json`
/// staging record matching the folder's ID.
pub fn has_recognised_model_record(root: &Path) -> bool {
    if !regular_path(root, true) {
        return false;
    }
    let Some(id) = root.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    verified_marker(root, id)
        .ok()
        .flatten()
        .is_some_and(|record| !record.files.is_empty())
        || staging_record(root).ok().flatten().is_some()
}

fn model_shape(root: &Path) -> Result<Option<Shape>> {
    fn add(shape: &mut Shape, relative: String, is_dir: bool) {
        shape.dirs.extend(
            relative
                .match_indices('/')
                .map(|(index, _)| relative[..index].to_owned()),
        );
        if is_dir {
            shape.dirs.push(relative);
        } else {
            shape.files.push(relative);
        }
    }

    let Some(id) = root.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    let mut shape = Shape {
        files: Vec::new(),
        // A crash can leave these empty after the ownership record is gone.
        // The files inside still require an inventory.
        dirs: vec![".partial".into(), ".partial/.resume".into()],
        trees: Vec::new(),
        models: Vec::new(),
        meetings: Vec::new(),
        atomic: vec![
            ".verified".into(),
            format!(".partial/{MODEL_PARTIAL_RECORD}"),
        ],
        literal: true,
        meeting_media: None,
        visual_files: BTreeMap::new(),
        library_root: false,
        profile_storage: None,
    };
    if let Some(marker) = verified_marker(root, id)? {
        // The marker lists installed files only. Staging belongs to the
        // download's own record.
        shape.files.push(".verified".into());
        if model_entries(&root.join(MODEL_PARTIAL_RECORD), id)?
            .is_some_and(|record| record.files.iter().any(|file| file == ".verified"))
        {
            shape.files.push(MODEL_PARTIAL_RECORD.into());
        }
        for VerifiedFileRecord { path } in marker.files {
            add(&mut shape, path, false);
        }
    }
    let partial = root.join(".partial");
    if let Some(entries) = staging_record(root)? {
        shape.files.push(format!(".partial/{MODEL_PARTIAL_RECORD}"));
        // Install records each top-level entry before renaming it out of
        // staging. A root name is BroScribe's only once that entry has moved;
        // a staged copy removed some other way proves nothing.
        let moved = |path: &str| {
            let top = path.split('/').next().unwrap_or(path);
            entries.moved.iter().any(|name| name == top)
                && std::fs::symlink_metadata(partial.join(top))
                    .is_err_and(|error| error.kind() == ErrorKind::NotFound)
        };
        for path in &entries.files {
            add(&mut shape, format!(".partial/{path}"), false);
            if moved(path) {
                add(&mut shape, path.clone(), false);
            }
        }
        for path in &entries.dirs {
            add(&mut shape, format!(".partial/{path}"), true);
            if moved(path) {
                add(&mut shape, path.clone(), true);
            }
        }
        for path in &entries.sources {
            add(&mut shape, format!(".partial/{path}"), false);
        }
    }
    Ok(Some(shape))
}

#[derive(Clone)]
enum Task {
    Visual(visual::UninstallFile),
    File { socket: bool },
    EmptyDir,
    Tree,
}

#[derive(Default)]
pub struct Cleanup {
    pub changed: bool,
    pub kept: Vec<PathBuf>,
}

fn is_ownership_record(path: &Path, ignore_case: bool) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let index_db = Path::new(paths::INDEX_DB)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("broscribe.sqlite");
    let records = [
        ".verified",
        MODEL_PARTIAL_RECORD,
        paths::MEETING_JSON,
        paths::MEETING_MD,
        index_db,
        ".broscribe-profile",
        ".broscribe-profile-location",
    ];
    records
        .iter()
        .any(|record| matches_literal(name, record, ignore_case))
}

/// Tie-breaker within tier 1 at equal path depth:
/// - Inside `.partial/`: delete `.verified` before `.entries.json`, because
///   `.partial/.entries.json` is what proves ownership of staged files.
/// - At the model root: delete `.entries.json` before `.verified`, because
///   `.verified` is what proves ownership of the leftover published
///   `.entries.json` after an interrupted publication.
fn ownership_record_role_rank(path: &Path, ignore_case: bool) -> u8 {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return 0;
    };
    let in_partial = path
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|parent| parent.to_str())
        .is_some_and(|parent| matches_literal(parent, ".partial", ignore_case));
    if in_partial {
        u8::from(matches_literal(name, MODEL_PARTIAL_RECORD, ignore_case))
    } else {
        u8::from(matches_literal(name, ".verified", ignore_case))
    }
}

/// Orders deletions so payloads and trees go first (deepest first), ownership
/// records stay on disk until every dependent file they identify is gone
/// (deepest first, with sibling role tie-breaking), and empty directories are
/// removed last (deepest first).
fn sort_cleanup_tasks(tasks: &mut [(PathBuf, Task)], ignore_case: bool) {
    tasks.sort_by_key(|(path, task)| {
        let tier = match task {
            Task::EmptyDir => 2u8,
            Task::File { .. } if is_ownership_record(path, ignore_case) => 1u8,
            _ => 0u8,
        };
        let role_rank = if tier == 1 {
            ownership_record_role_rank(path, ignore_case)
        } else {
            0
        };
        (
            tier,
            std::cmp::Reverse(path.components().count()),
            role_rank,
        )
    });
}

/// Plan every removal before deleting anything. Unknown entries are left
/// untouched. The caller handles profile identity, overlap and admission.
pub fn clean(
    root: &Path,
    kind: &str,
    apply: bool,
    skip: &[&str],
    ignore_case: bool,
) -> Result<Cleanup> {
    let mut plan = plan_cleanup(root, &SHAPES[kind], skip, kind == "run", ignore_case)?;
    if apply {
        sort_cleanup_tasks(&mut plan.1, ignore_case);
    }
    finish_cleanup(root, plan, apply)
}

/// Removes a profile's own Activity receipts from a library being kept.
pub fn clean_profile_receipts(root: &Path, profile: &str, apply: bool) -> Result<Cleanup> {
    let dir = root.join(paths::INDEX_DIR);
    let mut cleanup = Cleanup::default();
    for folder in [root, &dir] {
        match std::fs::symlink_metadata(folder) {
            Ok(meta) if meta.is_dir() && !is_reparse(&meta) => {}
            Ok(_) => {
                cleanup.kept.push(folder.to_owned());
                return Ok(cleanup);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(cleanup),
            Err(error) => return Err(Error::io_at(folder, error)),
        }
    }
    let mut tasks = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(|error| Error::io_at(&dir, error))? {
        let path = entry.map_err(|error| Error::io_at(&dir, error))?.path();
        let owned = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                let target = broscribe_core::fsutil::atomic_temp_target(name)
                    .map_or(name, |(target, _)| target);
                CleanupReceipt::file_profile(target) == Some(profile)
            });
        if owned {
            tasks.push((path, Task::File { socket: false }));
        }
    }
    cleanup.changed = !apply && !tasks.is_empty();
    finish_cleanup(root, (cleanup, tasks), apply)
}

/// The model operations that share the cache ownership inventory.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ModelCleanup<'a> {
    Inspect,
    Remove,
    RestartDownload,
    /// Preserve inventoried source pairs within the current size of each slot.
    ResumeDownload(&'a [u64]),
    CheckInstall,
}

/// Plans model cache changes using the install and staging inventories.
/// A download refuses unknown entries before changing anything. Removing a
/// download leaves unknown entries alone. Callers serialize writes per model.
pub fn clean_model(root: &Path, mode: ModelCleanup<'_>) -> Result<(bool, Cleanup)> {
    let Some(mut shape) = model_shape(root)? else {
        return Ok((false, Cleanup::default()));
    };
    // Only a readable marker for this model lists its files.
    let verified = shape.files.iter().any(|file| file == ".verified");
    // The downloader reserves this filename, including a damaged marker.
    shape.files.push(".verified".into());
    let mut plan = plan_cleanup(root, &shape, &[], false, cfg!(windows))?;
    let has_files = plan
        .1
        .iter()
        .any(|(_, task)| matches!(task, Task::File { .. }));
    // Finder and Explorer metadata never names a model file, so it neither
    // blocks a download nor keeps an emptied model folder around.
    plan.0.kept.retain(|path| {
        let metadata = path != root
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(is_os_metadata)
            && std::fs::symlink_metadata(path)
                .is_ok_and(|meta| meta.is_file() && !is_reparse(&meta));
        if metadata {
            plan.1.push((path.clone(), Task::File { socket: false }));
        }
        !metadata
    });
    if mode == ModelCleanup::Inspect {
        return Ok((has_files, plan.0));
    }
    if !matches!(mode, ModelCleanup::Remove | ModelCleanup::RestartDownload)
        && let Some(path) = plan.0.kept.first()
    {
        let relative = path.strip_prefix(root).unwrap_or(Path::new(""));
        let location = if relative.as_os_str().is_empty() {
            "the model folder".into()
        } else {
            format!("the model folder ({})", relative.display())
        };
        return Err(Error::Service {
            code: "model_cache_has_other_files",
            message: format!(
                "BroScribe found an unrecognised entry in {location}. Move it out before downloading again."
            ),
        });
    }
    if mode == ModelCleanup::CheckInstall {
        return Ok((has_files, plan.0));
    }

    // Without a marker the folder holds no usable install, only what an
    // interrupted install had moved out of staging.
    // Explicit discard may run after an unrelated file appeared during
    // the download. Only discard inventoried staging files in that case.
    if mode == ModelCleanup::RestartDownload
        || (matches!(mode, ModelCleanup::ResumeDownload(_)) && verified)
    {
        let staging = root.join(".partial");
        plan.1.retain(|(path, _)| path.starts_with(&staging));
    }
    if let ModelCleanup::ResumeDownload(sizes) = mode
        && let Some(entries) = staging_record(root)?
    {
        let staging = root.join(".partial");
        // Free obsolete slots and oversized files before the first transfer.
        // A new revision may need this space for a different file.
        let mut keep = Vec::new();
        for (slot, &limit) in sizes.iter().enumerate() {
            let json = staging.join(".resume").join(format!("{slot}.json"));
            let part = json.with_extension("part");
            if entries.sources.contains(&format!(".resume/{slot}.json"))
                && entries.sources.contains(&format!(".resume/{slot}.part"))
                && regular_path(&json, false)
                && std::fs::symlink_metadata(&part)
                    .is_ok_and(|m| m.is_file() && !is_reparse(&m) && m.len() <= limit)
            {
                keep.extend([json, part]);
            }
        }
        // Keep the inventory and the common parent directories too.
        if !keep.is_empty() {
            keep.push(staging.join(MODEL_PARTIAL_RECORD));
            plan.1
                .retain(|(path, _)| !keep.iter().any(|file| file.starts_with(path)));
        }
    }
    // Keep ownership records until their payloads are gone, including when
    // a locked file causes removal to be retried.
    sort_cleanup_tasks(&mut plan.1, cfg!(windows));
    finish_cleanup(root, plan, true).map(|report| (has_files, report))
}

type CleanupPlan = (Cleanup, Vec<(PathBuf, Task)>);

fn plan_cleanup(
    root: &Path,
    shape: &Shape,
    skip: &[&str],
    allow_sockets: bool,
    ignore_case: bool,
) -> Result<CleanupPlan> {
    let mut cleanup = Cleanup::default();
    let mut tasks = Vec::new();
    let meta = match std::fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok((cleanup, tasks)),
        Err(error) => return Err(Error::io_at(root, error)),
    };
    if !meta.is_dir() || is_reparse(&meta) {
        cleanup.kept.push(root.to_path_buf());
        return Ok((cleanup, tasks));
    }
    plan(
        root,
        allow_sockets,
        shape,
        skip,
        ignore_case,
        &mut cleanup,
        &mut tasks,
    )?;
    Ok((cleanup, tasks))
}

/// Takes the staged entries a cleanup is about to delete off their
/// records' `moved` lists first. A staged copy deleted by an interrupted
/// cleanup then never reads as one that install moved to the model root.
/// Only staging folders inside `root`, with records cleanup accepts, change.
fn forget_moves(root: &Path, tasks: &[(PathBuf, Task)]) -> Result<()> {
    let mut staged: Vec<(&Path, Vec<&str>)> = Vec::new();
    for (path, _) in tasks {
        let Some((partial, name)) = path
            .ancestors()
            .take_while(|child| child.starts_with(root) && *child != root)
            .find_map(|child| {
                let parent = child.parent()?;
                (parent.file_name()? == ".partial")
                    .then_some((parent, child.file_name()?.to_str()?))
            })
        else {
            continue;
        };
        if name == MODEL_PARTIAL_RECORD {
            continue;
        }
        match staged.iter_mut().find(|(known, _)| *known == partial) {
            Some((_, names)) => names.push(name),
            None => staged.push((partial, vec![name])),
        }
    }
    for (partial, names) in staged {
        let Some(model) = partial.parent().filter(|model| model.starts_with(root)) else {
            continue;
        };
        let Some(mut entries) = staging_record(model)? else {
            continue;
        };
        let before = entries.moved.len();
        entries.moved.retain(|name| !names.contains(&name.as_str()));
        if entries.moved.len() != before {
            entries.save(partial)?;
        }
    }
    Ok(())
}

fn finish_cleanup(root: &Path, (mut cleanup, tasks): CleanupPlan, apply: bool) -> Result<Cleanup> {
    if apply {
        forget_moves(root, &tasks)?;
        for (path, task) in tasks {
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(Error::io_at(&path, error)),
            };
            let parent_changed = path
                .ancestors()
                .skip(1)
                .take_while(|part| part.starts_with(root))
                .any(|parent| !regular_path(parent, true));
            if is_reparse(&meta) || parent_changed {
                cleanup.kept.push(path);
                continue;
            }
            let result = match task {
                Task::Visual(file) if meta.is_file() => {
                    if file.remove(root)? {
                        cleanup.changed = true;
                    } else {
                        cleanup.kept.push(path);
                    }
                    continue;
                }
                Task::Tree if meta.is_dir() => {
                    scan_tree(&path)?;
                    crate::release_layout::ReleaseLayout::Macos.validate_partial_archive(&path)?;
                    std::fs::remove_dir_all(&path)
                }
                Task::EmptyDir if meta.is_dir() => std::fs::remove_dir(&path),
                Task::File { socket } if permitted_leaf(&meta, socket) => {
                    std::fs::remove_file(&path)
                }
                _ => {
                    cleanup.kept.push(path);
                    continue;
                }
            };
            match result {
                Ok(()) => cleanup.changed = true,
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(error) => return Err(Error::io_at(&path, error)),
            }
        }
    }
    cleanup.kept.sort();
    Ok(cleanup)
}

/// The platform's separately located agent and UI sockets are removable
/// only while they are sockets. A file at the same name is kept.
pub fn clean_socket(path: &Path) -> Result<Cleanup> {
    let mut cleanup = Cleanup::default();
    match std::fs::symlink_metadata(path) {
        Ok(meta) if permitted_leaf(&meta, true) && !is_reparse(&meta) => {
            match std::fs::remove_file(path) {
                Ok(()) => cleanup.changed = true,
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(Error::io_at(path, error)),
            }
        }
        Ok(_) => cleanup.kept.push(path.to_path_buf()),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(Error::io_at(path, error)),
    }
    Ok(cleanup)
}

fn permitted_leaf(meta: &std::fs::Metadata, allow_socket: bool) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        if allow_socket {
            return meta.file_type().is_socket();
        }
    }
    #[cfg(windows)]
    if allow_socket {
        return false;
    }
    meta.is_file()
}

fn plan(
    root: &Path,
    allow_sockets: bool,
    shape: &Shape,
    skip: &[&str],
    ignore_case: bool,
    cleanup: &mut Cleanup,
    tasks: &mut Vec<(PathBuf, Task)>,
) -> Result<()> {
    let mut pending = vec![(root.to_path_buf(), String::new())];
    while let Some((folder, relative)) = pending.pop() {
        if !shape.library_root || folder != root {
            refuse_library(&folder)?;
        }
        for entry in std::fs::read_dir(&folder).map_err(|error| Error::io_at(&folder, error))? {
            let entry = entry.map_err(|error| Error::io_at(&folder, error))?;
            let path = entry.path();
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                cleanup.kept.push(path);
                continue;
            };
            if relative.is_empty()
                && skip
                    .iter()
                    .any(|part| *part == name || (ignore_case && part.eq_ignore_ascii_case(name)))
            {
                continue;
            }
            let key = if relative.is_empty() {
                name.to_owned()
            } else {
                format!("{relative}/{name}")
            };
            let profile_relative = shape.profile_relative(&key, ignore_case);
            let rule = profile_relative.as_deref().unwrap_or(&key);
            let has = |rules: &[String], key: &str| {
                rules.iter().any(|pat| {
                    if shape.literal {
                        matches_literal(key, pat, ignore_case)
                    } else {
                        matches_path(pat, key, ignore_case)
                    }
                })
            };
            let meta =
                std::fs::symlink_metadata(&path).map_err(|error| Error::io_at(&path, error))?;
            let socket = allow_sockets && key.ends_with(".sock");
            let regular_file = permitted_leaf(&meta, socket);
            if !is_reparse(&meta) {
                if regular_file && let Some(file) = shape.visual_files.get(&path) {
                    tasks.push((path, Task::Visual(file.clone())));
                    continue;
                }
                if regular_file
                    && (shape.meeting_media.as_deref().is_some_and(|name| {
                        name == key || (ignore_case && name.eq_ignore_ascii_case(&key))
                    }) || has(&shape.files, rule)
                        || atomic_target(rule).is_some_and(|target| has(&shape.atomic, &target)))
                {
                    tasks.push((path, Task::File { socket }));
                    continue;
                }
                if meta.is_dir()
                    && has(&shape.models, &key)
                    && let Some(model) = model_shape(&path)?
                {
                    plan(&path, false, &model, &[], ignore_case, cleanup, tasks)?;
                    continue;
                }
                if meta.is_dir() && has(&shape.meetings, &key) {
                    let record = meeting_record(&path);
                    if record.is_some() || markdown_identity(&path) {
                        let mut meeting_shape = SHAPES["meeting"].clone();
                        // Screen text is never on the name-only allowlist.
                        // A missing or unreadable ledger leaves it reported.
                        if let Some(id) = broscribe_core::lifecycle::meeting_id_of_folder(&path)
                            && record.as_ref().is_none_or(|m| m.id == id)
                        {
                            meeting_shape.visual_files =
                                visual::uninstall_files(root, &path, &id).unwrap_or_default();
                        }
                        meeting_shape.meeting_media =
                            record.as_ref().and_then(meeting_media).map(str::to_owned);
                        plan(
                            &path,
                            false,
                            &meeting_shape,
                            &[],
                            ignore_case,
                            cleanup,
                            tasks,
                        )?;
                    } else {
                        list_unrecognized_meeting(&path, &mut cleanup.kept)?;
                    }
                    continue;
                }
                if meta.is_dir() && has(&shape.trees, &key) {
                    scan_tree(&path)?;
                    crate::release_layout::ReleaseLayout::Macos.validate_partial_archive(&path)?;
                    tasks.push((path, Task::Tree));
                    continue;
                }
                if meta.is_dir() && has(&shape.dirs, rule) {
                    pending.push((path, key));
                    continue;
                }
            }
            cleanup.kept.push(path);
        }
        // Empty directories are removed only after their children.
        tasks.push((folder, Task::EmptyDir));
    }
    Ok(())
}

fn list_unrecognized_meeting(root: &Path, kept: &mut Vec<PathBuf>) -> Result<()> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        if regular_path(&path, true) {
            for entry in std::fs::read_dir(&path).map_err(|error| Error::io_at(&path, error))? {
                pending.push(entry.map_err(|error| Error::io_at(&path, error))?.path());
            }
        }
        kept.push(path);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::{
        config::CONFIG_FILE, lifecycle::JOURNAL_DIR, maintenance::PROFILE_MARKER,
        retention::PLAYBACK_CACHE_DIR,
    };

    #[test]
    fn interrupted_model_promotion_uses_partial_inventory_at_model_root() {
        let root = tempfile::tempdir().unwrap();
        let model = root.path().join("models/synthetic.model");
        let partial = model.join(".partial");
        let original = partial.join("assets/model.onnx");
        std::fs::create_dir_all(original.parent().unwrap()).unwrap();
        std::fs::write(&original, b"synthetic model").unwrap();
        ModelPartialEntries {
            id: "synthetic.model".into(),
            files: vec!["assets/model.onnx".into()],
            dirs: vec!["assets".into()],
            sources: Vec::new(),
            moved: vec!["assets".into()],
        }
        .save(&partial)
        .unwrap();
        std::fs::rename(partial.join("assets"), model.join("assets")).unwrap();
        let keep = model.join("assets/family.txt");
        std::fs::write(&keep, b"synthetic user file").unwrap();
        let cleanup = clean(root.path(), "data", true, &[], false).unwrap();
        assert!(cleanup.changed);
        assert_eq!(cleanup.kept, std::slice::from_ref(&keep));
        assert!(!partial.exists() && !model.join("assets/model.onnx").exists());
        assert_eq!(std::fs::read(keep).unwrap(), b"synthetic user file");
    }

    #[test]
    fn a_download_that_has_not_started_installing_owns_nothing_at_the_model_root() {
        let root = tempfile::tempdir().unwrap();
        let model = root.path().join("models/synthetic.model");
        let partial = model.join(".partial");
        std::fs::create_dir_all(partial.join("assets")).unwrap();
        std::fs::create_dir_all(model.join("assets")).unwrap();
        std::fs::write(partial.join("assets/model.onnx"), b"staged").unwrap();
        let keep = model.join("assets/model.onnx");
        std::fs::write(&keep, b"synthetic user file").unwrap();
        // A record from v0.1.0 lists the archive with the files and has no
        // install flag.
        std::fs::write(
            partial.join(MODEL_PARTIAL_RECORD),
            r#"{"id":"synthetic.model","files":["synthetic.tar.bz2","assets/model.onnx"],"dirs":["assets"]}"#,
        )
        .unwrap();
        let archive = model.join("synthetic.tar.bz2");
        std::fs::write(&archive, b"synthetic user copy").unwrap();
        clean(root.path(), "data", true, &[], false).unwrap();
        assert!(!partial.join("assets/model.onnx").exists());
        assert_eq!(std::fs::read(keep).unwrap(), b"synthetic user file");
        assert_eq!(std::fs::read(archive).unwrap(), b"synthetic user copy");
    }

    #[test]
    fn an_install_owns_only_the_root_entries_it_has_already_moved() {
        let root = tempfile::tempdir().unwrap();
        let model = root.path().join("models/synthetic.model");
        let partial = model.join(".partial");
        // `moved` left staging. `staged` was recorded but not yet renamed.
        // `removed` lost its staged copy to an interrupted removal.
        for top in ["moved", "staged", "removed"] {
            std::fs::create_dir_all(model.join(top)).unwrap();
        }
        std::fs::create_dir_all(partial.join("staged")).unwrap();
        std::fs::write(partial.join("staged/w.onnx"), b"staged").unwrap();
        std::fs::write(model.join("moved/w.onnx"), b"moved").unwrap();
        let keep = ["staged", "removed"].map(|top| model.join(top).join("w.onnx"));
        for path in &keep {
            std::fs::write(path, b"synthetic user file").unwrap();
        }
        ModelPartialEntries {
            id: "synthetic.model".into(),
            files: ["moved", "staged", "removed"]
                .map(|top| format!("{top}/w.onnx"))
                .into(),
            dirs: Vec::new(),
            sources: Vec::new(),
            moved: vec!["moved".into(), "staged".into()],
        }
        .save(&partial)
        .unwrap();
        let cleanup = clean(root.path(), "data", true, &[], false).unwrap();
        // Unclaimed root folders are kept whole, with the user's files.
        assert_eq!(
            cleanup.kept,
            vec![model.join("removed"), model.join("staged")]
        );
        assert!(!model.join("moved").exists());
        assert!(!partial.join("staged/w.onnx").exists());
        for path in keep {
            assert_eq!(std::fs::read(path).unwrap(), b"synthetic user file");
        }
    }

    #[test]
    fn deleting_a_staged_entry_first_takes_it_off_the_moved_list() {
        let root = tempfile::tempdir().unwrap();
        let partial = root.path().join("synthetic.model/.partial");
        std::fs::create_dir_all(partial.join("staged")).unwrap();
        ModelPartialEntries {
            id: "synthetic.model".into(),
            files: vec!["moved/w.onnx".into(), "staged/w.onnx".into()],
            dirs: Vec::new(),
            sources: Vec::new(),
            moved: vec!["moved".into(), "staged".into()],
        }
        .save(&partial)
        .unwrap();
        let tasks = [
            (partial.join("staged/w.onnx"), Task::File { socket: false }),
            (partial.join("staged"), Task::EmptyDir),
            (
                partial.join(MODEL_PARTIAL_RECORD),
                Task::File { socket: false },
            ),
        ];
        forget_moves(root.path(), &tasks).unwrap();
        let record: ModelPartialEntries =
            serde_json::from_slice(&std::fs::read(partial.join(MODEL_PARTIAL_RECORD)).unwrap())
                .unwrap();
        assert_eq!(record.moved, vec!["moved".to_owned()]);
    }

    #[test]
    fn moves_change_only_in_accepted_records_inside_the_cleanup() {
        let record = |id: &str| ModelPartialEntries {
            id: id.into(),
            files: vec!["work/w.onnx".into()],
            dirs: Vec::new(),
            sources: Vec::new(),
            moved: vec!["work".into()],
        };
        let moved = |partial: &Path| {
            serde_json::from_slice::<ModelPartialEntries>(
                &std::fs::read(partial.join(MODEL_PARTIAL_RECORD)).unwrap(),
            )
            .unwrap()
            .moved
        };
        // A record naming another model is not this folder's.
        let root = tempfile::tempdir().unwrap();
        let model = root.path().join("current");
        let partial = model.join(".partial");
        std::fs::create_dir_all(partial.join("work")).unwrap();
        record("previous").save(&partial).unwrap();
        let tasks = [(partial.join("work/w.onnx"), Task::File { socket: false })];
        forget_moves(&model, &tasks).unwrap();
        assert_eq!(moved(&partial), vec!["work".to_owned()]);
        // A cleanup inside another model's staging leaves that record alone.
        let other = root.path().join("other");
        let outer = other.join(".partial");
        let profile = outer.join("work/profile");
        std::fs::create_dir_all(&profile).unwrap();
        record("other").save(&outer).unwrap();
        let tasks = [(profile.join("config.toml"), Task::File { socket: false })];
        forget_moves(&profile, &tasks).unwrap();
        assert_eq!(moved(&outer), vec!["work".to_owned()]);
    }

    #[test]
    fn r43_uninstall_inventory_covers_profile_claims() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = crate::fakes::FakePaths::new(tmp.path());
        use crate::AppPaths as _;
        let claims = paths.profile_claims();
        let data = tmp.path().join("profile");
        drop(
            broscribe_core::maintenance::ModeLease::acquire_with_claims(
                &data,
                std::time::Duration::ZERO,
                Some(&claims),
            )
            .unwrap(),
        );
        let personal = claims.join("personal.txt");
        std::fs::write(&personal, b"keep").unwrap();
        assert_eq!(
            clean(&claims, "profile-claims", false, &[], false)
                .unwrap()
                .kept,
            [personal],
        );
    }

    #[test]
    fn r43_uninstall_inventory_removes_alternate_playback() {
        let cache = tempfile::tempdir().unwrap();
        let wav = cache.path().join(format!(
            "playback/{}.{}.wav",
            "a".repeat(64),
            "b".repeat(32)
        ));
        std::fs::create_dir_all(wav.parent().unwrap()).unwrap();
        std::fs::write(&wav, b"synthetic audio").unwrap();
        let unknown = wav.with_file_name("personal.wav");
        std::fs::write(&unknown, b"keep").unwrap();
        let result = clean(cache.path(), "cache", true, &[], false).unwrap();
        assert_eq!(result.kept, [unknown]);
        assert!(!wav.exists());
    }

    #[test]
    fn uninstall_removes_dictation_recents_and_only_owned_audio() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("dictation/audio")).unwrap();
        let owned = [
            "dictation/.lock",
            "dictation/recents.json",
            "dictation/.recents.json.tmp-42-12abcdef",
            "dictation/spellings.json",
            "dictation/.spellings.json.tmp-42-12abcdef",
            "dictation/mute-recovery.json",
            "dictation/.mute-recovery.json.tmp-42-12abcdef",
            "dictation/.scratch-0123456789abcdef.wav",
            "dictation/audio/d-0123456789abcdef.wav",
            "dictation/audio/.d-0123456789abcdef.wav.tmp-42-12abcdef",
        ];
        for path in owned {
            std::fs::write(root.path().join(path), b"synthetic data").unwrap();
        }
        let kept = root.path().join("dictation/audio/d-1123456789ABCDEF.wav");
        std::fs::write(&kept, b"other file").unwrap();

        let cleanup = clean(root.path(), "data", true, &[], false).unwrap();
        assert_eq!(cleanup.kept, std::slice::from_ref(&kept));
        assert!(owned.iter().all(|path| !root.path().join(path).exists()));
        assert_eq!(std::fs::read(kept).unwrap(), b"other file");
    }

    #[test]
    fn r55_uninstall_removes_cleanup_receipts_and_atomic_temps() {
        use broscribe_core::activity::CleanupReceipt;

        let tmp = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(tmp.path()).unwrap();
        CleanupReceipt::ScheduledStorage
            .publish(&lib, "Synthetic result".into(), &[])
            .unwrap();
        CleanupReceipt::ManualFolder
            .publish(&lib, "Synthetic result".into(), &[])
            .unwrap();
        let next = format!("cleanup-receipt-future-kind-{}.json", "a".repeat(64));
        for path in [
            format!(".index/{next}"),
            format!(".index/.{next}.tmp-42-12abcdef"),
        ] {
            std::fs::write(tmp.path().join(path), b"synthetic receipt").unwrap();
        }
        let unrelated = tmp.path().join(".index/cleanup-receipt-notes.json");
        std::fs::write(&unrelated, b"keep").unwrap();
        let result = clean(tmp.path(), "library", true, &[], false).unwrap();
        assert_eq!(result.kept, std::slice::from_ref(&unrelated));
        assert_eq!(
            std::fs::read_dir(unrelated.parent().unwrap())
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn r47_uninstall_inventory_removes_legacy_and_readable_playback() {
        use broscribe_core::ops::{playback_cache_candidate, playback_cache_path};

        let cache = tempfile::tempdir().unwrap();
        let profile_cache = cache
            .path()
            .join(".profiles/0123456789abcdef0123456789abcdef");
        let started_at = chrono::DateTime::parse_from_rfc3339("2026-12-05T09:25:00Z").unwrap();
        let hash = format!("12abef09{}", "a".repeat(56));
        let owned = [
            playback_cache_path(cache.path(), &hash),
            playback_cache_candidate(cache.path(), started_at, &hash, 1).unwrap(),
            playback_cache_candidate(&profile_cache, started_at, &hash, 2).unwrap(),
            profile_cache.join("playback/.broscribe-copy-Z0abcDEF12345678"),
        ];
        for path in &owned {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"synthetic audio").unwrap();
        }
        let personal = owned[1].with_file_name(format!(
            "{}-notes.wav",
            owned[1].file_stem().unwrap().to_string_lossy()
        ));
        std::fs::write(&personal, b"keep").unwrap();
        let personal_copy = owned[3].with_file_name(".broscribe-copy-notes");
        std::fs::write(&personal_copy, b"keep").unwrap();

        let result = clean(cache.path(), "cache", true, &[], false).unwrap();

        assert_eq!(result.kept.len(), 2);
        assert!(result.kept.contains(&personal));
        assert!(result.kept.contains(&personal_copy));
        assert!(owned.iter().all(|path| !path.exists()));
    }

    #[test]
    fn cleanup_names_follow_profile_writers() {
        let data = &SHAPES["data"];
        assert!(data.files.iter().any(|file| file == CONFIG_FILE));
        assert!(data.files.iter().any(|file| file == PROFILE_MARKER));
        assert!(data.dirs.iter().any(|dir| dir == JOURNAL_DIR));
        assert!(
            SHAPES["cache"]
                .dirs
                .iter()
                .any(|dir| dir == PLAYBACK_CACHE_DIR)
        );
    }

    #[cfg(unix)]
    #[test]
    fn separate_runtime_cleanup_removes_sockets_and_keeps_a_regular_app_sock() {
        use std::os::unix::net::UnixListener;
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let app = root.path().join("app.sock");
        let agent = root.path().join("broscribed.sock");
        let listener = UnixListener::bind(&agent).unwrap();
        std::fs::write(&app, b"synthetic user file").unwrap();
        let kept = clean_socket(&app).unwrap();
        assert!(!kept.changed && kept.kept == vec![app.clone()]);
        assert!(clean_socket(&agent).unwrap().changed);
        assert!(!agent.exists());
        drop(listener);
        assert_eq!(std::fs::read(app).unwrap(), b"synthetic user file");
    }

    #[test]
    fn recursive_backup_cleanup_refuses_a_meeting_library() {
        let root = tempfile::tempdir().unwrap();
        let backup = root.path().join("BroScribe-1.0.0-42-20261126T010000Z.app");
        let meetings = backup.join("Contents/2024/11/synthetic");
        std::fs::create_dir_all(&meetings).unwrap();
        std::fs::write(meetings.join(paths::MEETING_JSON), "{}").unwrap();
        let result = clean(root.path(), "app-backups", true, &[], false);
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("contains a BroScribe library")
        );
        assert!(meetings.join(paths::MEETING_JSON).exists());
    }
}

#[cfg(test)]
mod parity {
    use super::*;
    use serde_json::{Value, json};

    fn sample(pattern: &str) -> String {
        pattern
            .chars()
            .map(|token| match token {
                '*' => "synthetic-1".into(),
                '#' | '>' => "42".into(),
                '~' => "a".repeat(64),
                '%' => "1.0.0-42-20261126T010000Z".into(),
                '@' => "synthetic.model-1".into(),
                '+' | '&' => "synthetic".into(),
                '!' => "20261126T010000-synthetic".into(),
                '(' => "2026-12-05-0925-12abef09".into(),
                ')' => format!("scheduled-storage-{}", "a".repeat(64)),
                '?' => format!("{}.{}", "a".repeat(64), "b".repeat(32)),
                '^' => "12abef".into(),
                '=' => "000042".into(),
                ':' => "aiff".into(),
                '$' => "A0b1C2".into(),
                '|' => "Z0abcDEF12345678".into(),
                ';' => "2026".into(),
                '{' => "11".into(),
                '[' => "1234abcdef123456".into(),
                '<' => "0123456789abcdef0123456789abcdef".into(),
                ']' => "j-1234abcdef123456-1795700000000".into(),
                '}' => format!("{}.wav", "b".repeat(32)),
                c => c.to_string(),
            })
            .collect()
    }

    fn orphan(path: &str) -> String {
        if let Some((parent, leaf)) = path.rsplit_once('/') {
            format!("{parent}/.{leaf}.tmp-42-12abcdef")
        } else {
            format!(".{path}.tmp-42-12abcdef")
        }
    }

    fn row(shape: &str, path: &str, kind: &str, pattern: Option<&str>, expected: bool) -> Value {
        let rules = &SHAPES[shape];
        let profile_relative = rules.profile_relative(path, true);
        let relative = profile_relative.as_deref().unwrap_or(path);
        let has = |patterns: &[String], path: &str| {
            patterns
                .iter()
                .any(|pattern| matches_path(pattern, path, true))
        };
        let actual = match kind {
            "file" => {
                has(&rules.files, relative)
                    || atomic_target(relative).is_some_and(|target| has(&rules.atomic, &target))
            }
            "dir" => has(&rules.dirs, relative),
            "trees" => has(&rules.trees, path),
            "models" => has(&rules.models, path),
            "meetings" => has(&rules.meetings, path),
            "pattern" => matches_path(pattern.unwrap(), path, true),
            "literal" => matches_literal(path, pattern.unwrap(), true),
            _ => unreachable!(),
        };
        assert_eq!(actual, expected, "{shape}/{path} ({kind}, {pattern:?})");
        json!({"shape": shape, "path": path, "type": kind, "pattern": pattern, "matches": actual})
    }

    /// B42-1: the name-only pass never deletes journal evidence; only the
    /// offline journal check may, after proving each file this capture's.
    #[test]
    fn r67_journal_evidence_is_kept_and_reported_by_the_name_only_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("journal/synthetic-1");
        std::fs::create_dir_all(&dir).unwrap();
        let names = [
            "roster.json",
            "calendar.json",
            "captions.jsonl",
            "title.json",
            broscribe_core::cleanup::VISUAL_CONTEXT,
            ".visual-context.json.mark",
        ];
        let paths = names.map(|name| dir.join(name));
        for path in &paths {
            std::fs::write(path, b"personal restored file").unwrap();
        }
        for apply in [false, true] {
            let cleaned = clean(tmp.path(), "data", apply, &[], false).unwrap();
            for path in &paths {
                assert!(cleaned.kept.contains(path), "{path:?}: {:?}", cleaned.kept);
                assert_eq!(std::fs::read(path).unwrap(), b"personal restored file");
            }
        }
    }

    #[test]
    fn r66_unverified_saved_marker_is_kept_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("journal/synthetic-1/.broscribe-saved.json");
        std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
        std::fs::write(&marker, b"unrelated personal file").unwrap();

        let cleaned = clean(dir.path(), "data", true, &[], false).unwrap();
        assert!(
            marker.is_file(),
            "name-only cleaner must not delete unverified .broscribe-saved.json"
        );
        assert_eq!(std::fs::read(&marker).unwrap(), b"unrelated personal file");
        assert!(
            cleaned.kept.contains(&marker),
            "unverified .broscribe-saved.json must be reported in kept: {:?}",
            cleaned.kept
        );
    }

    #[test]
    fn windows_cleanup_fixture_matches_rust() {
        let mut cases = Vec::new();
        for (kind, shape) in SHAPES.iter() {
            for (rules, entry_type) in [
                (&shape.files, "file"),
                (&shape.dirs, "dir"),
                (&shape.trees, "trees"),
                (&shape.models, "models"),
                (&shape.meetings, "meetings"),
                (&shape.atomic, "atomic"),
            ] {
                for pattern in rules {
                    let positive = sample(pattern);
                    cases.push(row(kind, &positive, "pattern", Some(pattern), true));
                    cases.push(row(
                        kind,
                        &format!("{positive}/extra"),
                        "pattern",
                        Some(pattern),
                        false,
                    ));
                    if entry_type == "atomic" {
                        let path = orphan(&positive);
                        cases.push(row(kind, &path, "file", None, true));
                        cases.push(row(kind, &format!("{path}-personal"), "file", None, false));
                    } else {
                        cases.push(row(kind, &positive, entry_type, None, true));
                    }
                }
            }
        }
        for (shape, name, kind, expected) in [
            (
                "data",
                "dictation/audio/d-1123456789ABCDEF.wav",
                "file",
                false,
            ),
            ("data", ".broscribe-profile-location", "file", true),
            ("data", &orphan(".broscribe-profile-location"), "file", true),
            ("data", "journal/.profiles", "dir", true),
            (
                "data",
                "journal/.profiles/0123456789abcdef0123456789abcdef/session/system/.open-checkpoint",
                "file",
                false,
            ),
            ("data", "journal/session/.notes.json.mark", "file", false),
            (
                "data",
                "journal/synthetic-1/.broscribe-saved.json",
                "file",
                false,
            ),
            (
                "data",
                "journal/synthetic-1/..broscribe-saved.json.mark",
                "file",
                false,
            ),
            (
                "data",
                "journal/synthetic-1/..broscribe-saved.json.tmp-42-12abcdef",
                "file",
                false,
            ),
            ("data", "journal/synthetic-1/roster.json", "file", false),
            ("data", "journal/synthetic-1/captions.jsonl", "file", false),
            ("data", "journal/synthetic-1/calendar.json", "file", false),
            ("data", "journal/synthetic-1/title.json", "file", false),
            (
                "data",
                "journal/synthetic-1/.roster.json.tmp-42-12abcdef",
                "file",
                false,
            ),
            (
                "data",
                "journal/session/other/.open-checkpoint",
                "file",
                false,
            ),
            (
                "data",
                "journal/.profiles/0123456789abcdef0123456789abcdef/session/.session.json.tmp-42-12abcdef",
                "file",
                true,
            ),
            (
                "data",
                "journal/synthetic/.session.json.tmp-4294967296-12abcdef",
                "file",
                false,
            ),
            (
                "data",
                "journal/synthetic/.session.json.tmp-42-12ABCDEF",
                "file",
                false,
            ),
            (
                "data",
                "journal/.profiles/0123456789abcdef0123456789abcdef/session/mic/000000.f32",
                "file",
                false,
            ),
            ("cache", ".profiles", "dir", true),
            (
                "cache",
                &format!(
                    ".profiles/0123456789abcdef0123456789abcdef/playback/{}.wav",
                    "a".repeat(64)
                ),
                "file",
                true,
            ),
            ("cache", ".profiles/family/playback", "dir", false),
            (
                "cache",
                ".profiles/0123456789abcdef0123456789abcdef/playback/.broscribe-copy-Z0abcDEF12345678",
                "file",
                true,
            ),
            ("cache", "playback/.broscribe-copy-notes", "file", false),
            (
                "cache",
                "playback/.broscribe-copy-Z0abcDEF1234567!",
                "file",
                false,
            ),
            (
                "cache",
                "playback/.broscribe-copy-Z0abcDEF12345678",
                "dir",
                false,
            ),
            (
                "cache",
                "other/.broscribe-copy-Z0abcDEF12345678",
                "file",
                false,
            ),
            (
                "cache",
                ".profiles/0123456789abcdef0123456789abcdef/playback/2026-12-05-0925-12ABEF09-2.wav",
                "file",
                true,
            ),
            (
                "cache",
                "playback/2026-12-05-0925-12abef09-1.wav",
                "file",
                false,
            ),
            (
                "cache",
                "playback/2026-12-05-0925-12abef09-02.wav",
                "file",
                false,
            ),
            (
                "cache",
                "playback/2026-12-05-0925-12abef09-.wav",
                "file",
                false,
            ),
            (
                "cache",
                "playback/2026-12-05-0925-12abef09-notes.wav",
                "file",
                false,
            ),
            (
                "cache",
                "playback/2026-12-05-0925-12abef0.wav",
                "file",
                false,
            ),
            (
                "cache",
                "playback/2026-12-05-09x5-12abef09.wav",
                "file",
                false,
            ),
            (
                "cache",
                "playback/2026-12-05-0925-12abef09-18446744073709551616.wav",
                "file",
                false,
            ),
            (
                "cache",
                ".profiles/0123456789abcdef0123456789abcdef/.profiles",
                "dir",
                false,
            ),
            (
                "data",
                "integrations/google/photos/p-family.img",
                "file",
                false,
            ),
            (
                "data",
                "integrations/google/photos/3/p-AB1234.img",
                "file",
                false,
            ),
            (
                "data",
                "integrations/google/photos/3/.p-family.img.tmp-42-12abcdef",
                "file",
                false,
            ),
            ("data", "logs/broscribed.log.bak", "file", false),
            ("data", "logs/broscribe.log.old", "file", false),
            ("data", "journal/synthetic/mic/notes.f32", "file", false),
            (
                "data",
                "journal/synthetic/system/0000001.f32",
                "file",
                false,
            ),
            (
                "data",
                "journal/synthetic/system/18446744073709551615.f32",
                "file",
                false,
            ),
            (
                "data",
                "journal/synthetic/system/18446744073709551616.f32",
                "file",
                false,
            ),
            ("data", "models/..", "dir", false),
            ("data", "models/...lock", "file", false),
            ("data", "bench/results/set.json", "file", false),
            ("data", "bench/RESULTS/set.json", "file", false),
            ("cache", "audio-check-personal.wav", "file", false),
            ("cache", "follow-up/Ab3dE6gH9jK2mN5p", "dir", true),
            (
                "cache",
                "follow-up/Ab3dE6gH9jK2mN5p/follow-up.ics",
                "file",
                true,
            ),
            (
                "cache",
                "follow-up/Ab3dE6gH9jK2mN5p/other.ics",
                "file",
                false,
            ),
            (
                "cache",
                "follow-up/Ab3dE6gH9jK2mN5p/follow-up.eml",
                "file",
                true,
            ),
            (
                "cache",
                "follow-up/Ab3dE6gH9jK2mN5p/notes.txt",
                "file",
                false,
            ),
            ("cache", "follow-up/short/follow-up.eml", "file", false),
            (
                "cache",
                "setup-capture/synthetic/broscribe-voice-1/try-input.M4A",
                "file",
                true,
            ),
            (
                "cache",
                "setup-capture/synthetic/broscribe-voice-1/try-input.aiff-notes",
                "file",
                false,
            ),
            ("meeting", "templates/notes.txt", "file", false),
            ("library", "2026/11/planning/meeting.md", "file", false),
            ("library", "people/p-family/person.md", "file", false),
            (
                "library",
                ".queue/j-1234abcdef123456/.broscribe-out-audio.0123456789abcdef0123456789abcdef.m4a/audio.0123456789abcdef0123456789abcdef.m4a",
                "file",
                false,
            ),
            (
                "library",
                ".queue/j-1234abcdef123456/.broscribe-out-audio.personal.m4a",
                "dir",
                false,
            ),
        ] {
            cases.push(row(shape, name, kind, None, expected));
        }
        for (pattern, value) in [
            ("~/sample", format!("{}/sample", "a".repeat(63))),
            (
                "?.zip",
                format!("{}.{}.zip", "a".repeat(64), "b".repeat(31)),
            ),
            (
                "]/job.json",
                "j-1234abcdef123456-01795700000000/job.json".into(),
            ),
            ("audio.}", format!("audio.{}.wav", "B".repeat(32))),
            ("batch-[.json", "batch-1234Abcdef123456.json".into()),
            ("try-input.:", "try-input.aiffnotes".into()),
            ("audio-check-$.wav", "audio-check-A0b1C.wav".into()),
            (";/11", "20260/11".into()),
            ("2026/{", "2026/1".into()),
            (
                "BroScribe-%.app",
                "BroScribe-1.0.0-42-20261126T010000Y.app".into(),
            ),
            ("photos/#", "photos/007".into()),
            ("photos/#", "photos/18446744073709551616".into()),
        ] {
            cases.push(row("data", &value, "pattern", Some(pattern), false));
        }
        for (path, expected) in [
            ("Assets/Éxample.onnx", true),
            ("Assets/éxample.onnx", false),
        ] {
            cases.push(row(
                "data",
                path,
                "literal",
                Some("assets/Éxample.onnx"),
                expected,
            ));
        }
        for (path, kind) in [
            ("integrations/google/photos/007/p-123abc.img", "file"),
            ("integrations/google/photos/007", "dir"),
            ("integrations/google/photos/+7", "dir"),
        ] {
            cases.push(row("data", path, kind, None, false));
        }
        for (pid, expected) in [("4294967295", true), ("4294967296", false), ("042", false)] {
            cases.push(row(
                "update-runner",
                &format!(".broscribe-update-runner.{pid}.tmp"),
                "file",
                None,
                expected,
            ));
        }
        cases.push(row("meeting", "audio.txt", "file", None, false));
        cases.push(row(
            "library",
            ".queue/batch-personal.json",
            "file",
            None,
            false,
        ));
        for (suffix, expected) in [
            ("-1", false),
            ("-2", true),
            ("-02", false),
            ("-4294967295", true),
            ("-4294967296", false),
        ] {
            let path = format!(
                "bench/results/20261126T010000-{}{suffix}.json",
                "a".repeat(64)
            );
            cases.push(row("data", &path, "file", None, expected));
        }

        let sample = tempfile::tempdir().unwrap();
        let mut evidence = Vec::new();
        for (name, dirs, files, detected) in [
            (
                "year-only",
                &["2026/11/planning"][..],
                &["2026/11/planning/notes.txt"][..],
                false,
            ),
            (
                "incomplete-skeleton",
                &[".index", "people"][..],
                &[][..],
                false,
            ),
            (
                "empty-skeleton",
                &[".index", "people", ".queue"][..],
                &[][..],
                true,
            ),
            ("index", &[][..], &[".index/broscribe.sqlite"][..], true),
            (
                "markdown",
                &[][..],
                &["2026/11/synthetic/meeting.md"][..],
                true,
            ),
            (
                "json",
                &[][..],
                &["2026/11/synthetic/meeting.json"][..],
                true,
            ),
            (
                "wrong-month",
                &[][..],
                &["2026/3/synthetic/meeting.json"][..],
                false,
            ),
            (
                "directory-not-file",
                &["2026/11/synthetic/meeting.json"][..],
                &[][..],
                false,
            ),
        ] {
            let root = sample.path().join(name);
            std::fs::create_dir(&root).unwrap();
            for dir in dirs {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            for file in files {
                let path = root.join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, b"synthetic file").unwrap();
            }
            assert_eq!(refuse_library(&root).is_err(), detected, "{name}");
            evidence.push(json!({"name":name, "dirs":dirs, "files":files, "detected":detected}));
        }
        let rows = |values: &[Value]| {
            values
                .iter()
                .map(|value| {
                    // Workspace features may enable serde_json's insertion order.
                    let fields: BTreeMap<_, _> = value.as_object().unwrap().iter().collect();
                    format!("    {}", serde_json::to_string(&fields).unwrap())
                })
                .collect::<Vec<_>>()
                .join(",\n")
        };
        let expected = format!(
            "{{\n  \"cases\": [\n{}\n  ],\n  \"evidence\": [\n{}\n  ]\n}}\n",
            rows(&cases),
            rows(&evidence)
        );
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../broscribe-platform-windows/tests/fixtures/cleanup-cases.json");
        if std::env::var_os("BROSCRIBE_REFRESH_CLEANUP_CASES").is_some() {
            std::fs::write(&fixture, &expected).unwrap();
        }
        assert_eq!(
            std::fs::read_to_string(&fixture).unwrap(),
            expected,
            "regenerate with BROSCRIBE_REFRESH_CLEANUP_CASES=1 cargo test -p broscribe-platform windows_cleanup_fixture_matches_rust"
        );
    }

    fn task_position(tasks: &[(PathBuf, Task)], suffix: &str, kind: &str) -> usize {
        tasks
            .iter()
            .position(|(path, _)| path.ends_with(suffix))
            .unwrap_or_else(|| panic!("missing {kind} for {suffix}"))
    }

    #[test]
    fn bulk_cleanup_deletes_payloads_before_ownership_records_so_retries_keep_proving_ownership() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Library meeting with `meeting.json`, `meeting.md`, `audio.m4a`,
        //    `roster.json`, and an unknown user file.
        let lib_root = dir.path().join("library");
        let lib = broscribe_core::Library::open(&lib_root).unwrap();
        let meeting_dir = lib_root.join("2026/04/m-000001");
        std::fs::create_dir_all(&meeting_dir).unwrap();
        let mut meeting = broscribe_core::schema::Meeting::new(
            broscribe_core::MeetingId::parse("m-000001").unwrap(),
            broscribe_core::schema::Source::Recording,
            chrono::Utc::now().fixed_offset(),
        );
        meeting.recording = Some(broscribe_core::schema::Recording {
            state: broscribe_core::schema::RecordingState::Available,
            handling: broscribe_core::schema::Handling::Copy,
            path: PathBuf::from("audio.m4a"),
            original_path: None,
            sha256: "ab".repeat(32),
            bytes: 15,
            source_sha256: None,
            sources: Vec::new(),
            retention_override: None,
            delete_after: None,
        });
        broscribe_core::fsutil::write_json_atomic(&meeting_dir.join(paths::MEETING_JSON), &meeting)
            .unwrap();
        let md = broscribe_core::render::render_meeting_md(
            &meeting,
            &broscribe_core::render::PeopleLookup::default(),
        )
        .unwrap();
        std::fs::write(meeting_dir.join(paths::MEETING_MD), md).unwrap();
        std::fs::write(meeting_dir.join("audio.m4a"), b"synthetic audio").unwrap();
        std::fs::write(meeting_dir.join("roster.json"), b"{}").unwrap();
        std::fs::write(meeting_dir.join("user-notes.txt"), b"keep me").unwrap();
        drop(lib);

        let mut plan = plan_cleanup(&lib_root, &SHAPES["library"], &[], false, false).unwrap();
        sort_cleanup_tasks(&mut plan.1, false);
        let pos = |suffix: &str| task_position(&plan.1, suffix, "task");
        assert!(pos("audio.m4a") < pos(paths::MEETING_JSON));
        assert!(pos("audio.m4a") < pos(paths::MEETING_MD));
        assert!(pos("roster.json") < pos(paths::MEETING_JSON));
        assert!(pos(paths::MEETING_JSON) < pos("m-000001"));

        // Simulate failure right at `audio.m4a` (before tier-1 records run):
        // executing tasks prior to `audio.m4a` leaves `meeting.json` intact so
        // a fresh `clean()` retry still proves ownership of `audio.m4a` and
        // deletes it while leaving `user-notes.txt` untouched.
        let audio_idx = pos("audio.m4a");
        finish_cleanup(
            &lib_root,
            (Cleanup::default(), plan.1[..audio_idx].to_vec()),
            true,
        )
        .unwrap();
        assert!(meeting_dir.join(paths::MEETING_JSON).is_file());
        assert!(meeting_dir.join("audio.m4a").is_file());

        let retried = clean(&lib_root, "library", true, &[], false).unwrap();
        assert!(retried.changed);
        assert!(!meeting_dir.join("audio.m4a").exists());
        assert!(!meeting_dir.join(paths::MEETING_JSON).exists());
        assert!(!meeting_dir.join(paths::MEETING_MD).exists());
        assert!(meeting_dir.join("user-notes.txt").is_file());

        // 2. Bulk profile data cleanup with a verified model directory:
        //    payload (`weights.bin`) must come before `.verified` and
        //    `.broscribe-profile`, so an interrupted payload removal still
        //    proves model ownership on a fresh retry.
        let data_root = dir.path().join("data");
        let model_dir = data_root.join("models/synth-model");
        std::fs::create_dir_all(&model_dir).unwrap();
        std::fs::write(data_root.join(".broscribe-profile"), b"{}").unwrap();
        std::fs::write(model_dir.join("weights.bin"), b"synthetic weights").unwrap();
        std::fs::write(
            model_dir.join(".verified"),
            serde_json::to_vec(&json!({
                "id": "synth-model",
                "files": [{ "path": "weights.bin" }]
            }))
            .unwrap(),
        )
        .unwrap();

        let mut data_plan = plan_cleanup(&data_root, &SHAPES["data"], &[], false, false).unwrap();
        sort_cleanup_tasks(&mut data_plan.1, false);
        let dpos = |suffix: &str| task_position(&data_plan.1, suffix, "data task");
        assert!(dpos("weights.bin") < dpos(".verified"));
        assert!(dpos("weights.bin") < dpos(".broscribe-profile"));
        assert!(dpos(".verified") < dpos("synth-model"));

        let weights_idx = dpos("weights.bin");
        finish_cleanup(
            &data_root,
            (Cleanup::default(), data_plan.1[..weights_idx].to_vec()),
            true,
        )
        .unwrap();
        assert!(model_dir.join(".verified").is_file());
        assert!(model_dir.join("weights.bin").is_file());

        let retried_data = clean(&data_root, "data", true, &[], false).unwrap();
        assert!(retried_data.changed);
        assert!(!model_dir.exists());
        assert!(!data_root.exists());
    }

    #[test]
    fn interrupted_model_publication_deletes_sibling_records_in_dependency_order() {
        let setup = |root: &Path| {
            let model_dir = root.join("models/pub-model");
            let partial = model_dir.join(".partial");
            std::fs::create_dir_all(&partial).unwrap();
            std::fs::write(model_dir.join("weights.bin"), b"published weights").unwrap();
            std::fs::write(
                model_dir.join(".verified"),
                serde_json::to_vec(&json!({
                    "id": "pub-model",
                    "files": [{ "path": "weights.bin" }]
                }))
                .unwrap(),
            )
            .unwrap();
            // Leftover root `.entries.json` from an interrupted publication:
            // recognized only while sibling `.verified` is still present.
            std::fs::write(
                model_dir.join(MODEL_PARTIAL_RECORD),
                serde_json::to_vec(&json!({
                    "id": "pub-model",
                    "files": ["weights.bin", ".verified"],
                    "dirs": []
                }))
                .unwrap(),
            )
            .unwrap();
            // Staged `.partial/.verified` is recognized only while sibling
            // `.partial/.entries.json` is still present.
            std::fs::write(partial.join("staged.bin"), b"staged weights").unwrap();
            std::fs::write(partial.join(".verified"), b"{}").unwrap();
            ModelPartialEntries {
                id: "pub-model".into(),
                files: vec!["staged.bin".into(), ".verified".into()],
                dirs: Vec::new(),
                sources: Vec::new(),
                moved: Vec::new(),
            }
            .save(&partial)
            .unwrap();
            model_dir
        };

        for stop_at in [
            ".partial/.verified",
            ".partial/.entries.json",
            "pub-model/.entries.json",
            "pub-model/.verified",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let model_dir = setup(dir.path());
            let mut plan = plan_cleanup(dir.path(), &SHAPES["data"], &[], false, false).unwrap();
            sort_cleanup_tasks(&mut plan.1, false);
            let pos = |suffix: &str| task_position(&plan.1, suffix, "task");
            assert!(pos(".partial/staged.bin") < pos(".partial/.verified"));
            assert!(pos(".partial/.verified") < pos(".partial/.entries.json"));
            assert!(pos(".partial/.entries.json") < pos("pub-model/.entries.json"));
            assert!(pos("weights.bin") < pos("pub-model/.entries.json"));
            assert!(pos("pub-model/.entries.json") < pos("pub-model/.verified"));

            let stop_idx = pos(stop_at);
            finish_cleanup(
                dir.path(),
                (Cleanup::default(), plan.1[..stop_idx].to_vec()),
                true,
            )
            .unwrap();
            // Retrying from scratch after stopping at `stop_at` must recognize
            // and remove every remaining record with zero foreign stragglers.
            let retried = clean(dir.path(), "data", true, &[], false).unwrap();
            assert!(
                retried.kept.is_empty(),
                "stop_at={stop_at} left kept={:?}",
                retried.kept
            );
            assert!(!model_dir.exists(), "stop_at={stop_at} left model dir");
        }
    }

    #[test]
    fn unreadable_published_entries_stops_cleanup_before_deleting_verified_and_retries_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let model_dir = dir.path().join("models/locked-model");
        std::fs::create_dir_all(&model_dir).unwrap();
        let weights = model_dir.join("weights.bin");
        let verified = model_dir.join(".verified");
        let entries = model_dir.join(MODEL_PARTIAL_RECORD);
        std::fs::write(&weights, b"published weights").unwrap();
        std::fs::write(
            &verified,
            serde_json::to_vec(&json!({
                "id": "locked-model",
                "files": [{ "path": "weights.bin" }]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            &entries,
            serde_json::to_vec(&json!({
                "id": "locked-model",
                "files": ["weights.bin", ".verified"],
                "dirs": []
            }))
            .unwrap(),
        )
        .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // Root ignores 0o000 permissions on Unix; skip only if euid == 0.
            if unsafe { libc::geteuid() } != 0 {
                std::fs::set_permissions(&entries, std::fs::Permissions::from_mode(0o000)).unwrap();
                let res = clean(dir.path(), "data", true, &[], false);
                std::fs::set_permissions(&entries, std::fs::Permissions::from_mode(0o600)).unwrap();
                assert!(res.is_err(), "unreadable .entries.json must fail cleanup");
                assert!(
                    verified.is_file(),
                    ".verified must stay intact when .entries.json cannot be read"
                );
                assert!(entries.is_file());
                assert!(weights.is_file());
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt as _;
            let lock = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&entries)
                .unwrap();
            let res = clean(dir.path(), "data", true, &[], true);
            drop(lock);
            assert!(res.is_err(), "locked .entries.json must fail cleanup");
            assert!(
                verified.is_file(),
                ".verified must stay intact when .entries.json cannot be read"
            );
            assert!(entries.is_file());
        }

        // Once readable again, a fresh cleanup recognizes and removes everything.
        let retried = clean(dir.path(), "data", true, &[], cfg!(windows)).unwrap();
        assert!(retried.kept.is_empty(), "kept={:?}", retried.kept);
        assert!(!model_dir.exists());
    }
}
