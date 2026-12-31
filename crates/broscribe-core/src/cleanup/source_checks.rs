//! Tests read production source with these checks, so that no recording is
//! written where a removal would not find it, and nothing is deleted or
//! inspected outside [`cleanup`](super). Only tests are built with them.

use std::ops::Range;

/// Every place a recording-derived file is written (design.md, "Deletion
/// and cleanup invariants", 6): the one list a recording's removal plans
/// from. The source check [`unlisted_recording_writers`] fails a production
/// line that writes recording audio without being listed here.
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
            (
                "broscribe-capture/src/journal.rs",
                "pub fn verify_restored_same_inode_chunk(",
            ),
            (
                "broscribe-capture/src/journal.rs",
                "pub fn verify_restored_original_open_chunk(",
            ),
            (
                "broscribe-capture/src/journal.rs",
                "pub fn verify_checkpoint_covered_copy(",
            ),
            (
                "broscribe-capture/src/journal.rs",
                "pub fn has_missing_created_open_chunk(",
            ),
            (
                "broscribe-capture/src/journal.rs",
                "fn build_partial_rescue(",
            ),
            ("broscribe-capture/src/journal.rs", "pub fn read_chunk("),
            (
                "broscribe-capture/src/journal.rs",
                "pub fn read_chunk_into(",
            ),
            // Final processing checks the marked path before planning its timelines.
            (
                "broscribe-pipeline/src/record.rs",
                "if let Some(prior_chunk) = saved_chunk.filter(|_| chunk.recovered) {",
            ),
            (
                "broscribe-pipeline/src/record.rs",
                "if let Some(mark) = &chunk.mark {",
            ),
            (
                "broscribe-pipeline/src/record.rs",
                "if chunk.frames == Some(0) && chunk.recovered && chunk.mark.is_none() {",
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
    (
        "broscribe-cli/src/cmd/audio_check.rs",
        "fn measure_standalone(",
    ),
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
    "WavWriter::",
];

/// Production lines of `source` (outside every `#[cfg(test)]` item: a test
/// module, a test-only function or `thread_local!`, wherever it is in the
/// file), as a mask over its lines. A scan that stopped at the first
/// test-only attribute would miss production code after it (R19A-4).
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

/// The production lines of the item whose first line holds `name`, up to the
/// closing brace at that line's indentation.
pub(super) fn region(lines: &[&str], production: &[bool], name: &str) -> Option<Range<usize>> {
    let start = (0..lines.len()).position(|n| production[n] && lines[n].contains(name))?;
    let indent = &lines[start][..lines[start].len() - lines[start].trim_start().len()];
    let close = format!("{indent}}}");
    let stop = lines[start..].iter().position(|l| *l == close);
    Some(start..stop.map_or(lines.len(), |n| start + n + 1))
}

/// The source check of the recording-location list: the lines of `source`
/// (workspace path `file`) outside `#[cfg(test)]` items that write
/// recording audio ([`RECORDING_WRITES`]) outside every writer region
/// [`RECORDING_LOCATIONS`] lists for that file, or a `use`/`const` line.
/// `regions_not_found` gets every listed writer region that is gone, so a
/// rename cannot switch the check off.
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
        match region(&lines, &production, name) {
            Some(range) => listed[range].fill(true),
            None => found.push(format!("{path}: listed writer {name:?} not found")),
        }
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

/// Calls that unlink or move away files.
const UNLINKS: &[&str] = &[
    "remove_file(",
    "remove_dir_all(",
    "remove_dir(",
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
pub fn unlinks_outside_remove(file: &str, source: &str, allowed: &[&str]) -> Vec<String> {
    let lines: Vec<&str> = source.lines().collect();
    let production = production_lines(source);
    let mut found = Vec::new();
    let mut skip = vec![false; lines.len()];
    for name in allowed {
        match region(&lines, &production, name) {
            Some(range) => skip[range].fill(true),
            None => found.push(format!("{file}: allowed region {name:?} not found")),
        }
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
pub(super) fn contains_token(code: &str, token: &str) -> bool {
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
pub fn unchecked_inspections(file: &str, source: &str, regions: &[&str]) -> Vec<String> {
    let lines: Vec<&str> = source.lines().collect();
    let production = production_lines(source);
    let mut found = Vec::new();
    for name in regions {
        let range = if name.is_empty() {
            0..lines.len()
        } else if let Some(range) = region(&lines, &production, name) {
            range
        } else {
            found.push(format!("{file}: region {name:?} not found"));
            continue;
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
