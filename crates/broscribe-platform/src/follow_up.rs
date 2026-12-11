//! Opening follow-up drafts (design §3.2): an unsent e-mail, a calendar
//! invite and system reminders. The core renders and validates the `.eml` and
//! `.ics` text; an implementation stages it in a private file under the cache
//! folder and hands the file's path to the operating system, so a draft's
//! text never appears in a child process's arguments.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub use broscribe_core::follow_up::{CalendarInviteDraft, EmailDraft, TaskDraft};

use crate::{Result, write_atomic_with_mode};

/// Cache subfolder that holds staged drafts: `follow-up/<16 letters and digits>/<stem>.<ext>`.
pub const FOLLOW_UP_DIR: &str = "follow-up";
/// Staged drafts older than this are removed the next time one is staged.
const STAGED_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_STEM_CHARS: usize = 40;
const DEFAULT_STEM: &str = "follow-up";

pub trait FollowUpLauncher: Send + Sync {
    /// Opens `draft` in the default mail client as an unsent message.
    fn open_mail_draft(&self, draft: &EmailDraft) -> Result<()>;
    /// Opens `draft` in the default calendar app. `filename_stem` names the
    /// staged file; it is sanitised, so any text is safe.
    fn open_calendar_invite(&self, draft: &CalendarInviteDraft, filename_stem: &str) -> Result<()>;
    /// Whether [`Self::create_reminders`] can write to the system reminders.
    fn supports_native_reminders(&self) -> bool;
    /// Adds `tasks` to the system reminders and returns how many were added.
    fn create_reminders(&self, tasks: &[TaskDraft]) -> Result<usize>;
}

/// Renders `draft` and stages it as `<cache>/follow-up/<id>/<stem>.eml`.
pub fn stage_mail_draft(cache_dir: &Path, draft: &EmailDraft) -> Result<PathBuf> {
    stage(cache_dir, DEFAULT_STEM, "eml", &draft.render_eml()?)
}

/// Renders `draft` and stages it as `<cache>/follow-up/<id>/<stem>.ics`.
pub fn stage_calendar_invite(
    cache_dir: &Path,
    draft: &CalendarInviteDraft,
    filename_stem: &str,
) -> Result<PathBuf> {
    stage(cache_dir, filename_stem, "ics", &draft.render_ics()?)
}

/// A file stem of ASCII letters, digits, `-` and `_` only, so it can never
/// name another folder; anything else becomes `-`.
pub fn sanitize_stem(stem: &str) -> String {
    let mut clean = String::new();
    for c in stem.chars() {
        let c = if c.is_ascii_alphanumeric() || c == '_' {
            c
        } else {
            '-'
        };
        if c != '-' || !clean.ends_with('-') {
            clean.push(c);
        }
    }
    let clean = clean.trim_matches('-');
    match clean
        .get(..MAX_STEM_CHARS)
        .unwrap_or(clean)
        .trim_end_matches('-')
    {
        "" => DEFAULT_STEM.to_owned(),
        stem => stem.to_owned(),
    }
}

fn stage(cache_dir: &Path, stem: &str, extension: &str, text: &str) -> Result<PathBuf> {
    let root = cache_dir.join(FOLLOW_UP_DIR);
    create_private_dir(&root)?;
    remove_stale(&root);
    // A fresh folder with a random 16-character name, owner-only on Unix.
    let mut folder = tempfile::Builder::new();
    folder.prefix("").rand_bytes(16);
    #[cfg(unix)]
    folder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    let folder = folder.tempdir_in(&root)?.keep();
    let path = folder.join(format!("{}.{extension}", sanitize_stem(stem)));
    write_atomic_with_mode(&path, text.as_bytes(), Some(0o600))?;
    Ok(path)
}

fn create_private_dir(path: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)?;
    Ok(())
}

/// Best effort: removes staged files past their lifetime, then their folders
/// if they are empty. Anything else in the folder is left alone.
fn remove_stale(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for folder in entries.flatten().map(|entry| entry.path()) {
        let Ok(files) = std::fs::read_dir(&folder) else {
            continue;
        };
        for file in files.flatten().map(|entry| entry.path()) {
            let staged = matches!(
                file.extension().and_then(|e| e.to_str()),
                Some("eml" | "ics")
            );
            let stale = std::fs::symlink_metadata(&file)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .is_some_and(|age| age > STAGED_LIFETIME);
            if staged && stale {
                let _ = std::fs::remove_file(&file);
            }
        }
        let _ = std::fs::remove_dir(&folder);
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone as _, Utc};

    use super::*;

    fn mail() -> EmailDraft {
        EmailDraft {
            to: vec!["ada@example.invalid".into()],
            subject: "Notes".into(),
            body: "Synthetic body".into(),
        }
    }

    fn invite() -> CalendarInviteDraft {
        CalendarInviteDraft {
            uid: "synthetic-1@broscribe.invalid".into(),
            title: "Plan".into(),
            start: Utc.with_ymd_and_hms(2026, 12, 14, 9, 0, 0).unwrap(),
            duration_minutes: 30,
            attendees: vec![],
            agenda: String::new(),
            dtstamp: Utc.with_ymd_and_hms(2026, 12, 12, 8, 0, 0).unwrap(),
        }
    }

    #[test]
    fn stems_cannot_name_another_folder() {
        for (stem, expected) in [
            ("../../etc/passwd", "etc-passwd"),
            ("..\\..\\x", "x"),
            ("Weekly sync: Q4", "Weekly-sync-Q4"),
            ("réunion", "r-union"),
            ("", "follow-up"),
            ("///", "follow-up"),
            (".", "follow-up"),
        ] {
            assert_eq!(sanitize_stem(stem), expected, "{stem:?}");
        }
        let long = sanitize_stem(&"a-".repeat(60));
        assert!(long.len() <= 40 && !long.ends_with('-'), "{long}");
    }

    #[test]
    fn staged_drafts_sit_in_a_private_folder_of_the_cache() {
        let cache = tempfile::tempdir().unwrap();
        let eml = stage_mail_draft(cache.path(), &mail()).unwrap();
        let ics = stage_calendar_invite(cache.path(), &invite(), "../Plan 1").unwrap();
        for (path, name) in [(&eml, "follow-up.eml"), (&ics, "Plan-1.ics")] {
            assert_eq!(path.file_name().unwrap(), name);
            let folder = path.parent().unwrap();
            assert_eq!(folder.parent().unwrap(), cache.path().join(FOLLOW_UP_DIR));
            let id = folder.file_name().unwrap().to_str().unwrap();
            assert!(id.len() == 16 && id.bytes().all(|b| b.is_ascii_alphanumeric()));
        }
        assert!(
            std::fs::read_to_string(&eml)
                .unwrap()
                .contains("X-Unsent: 1\r\n")
        );
        assert!(
            std::fs::read_to_string(&ics)
                .unwrap()
                .starts_with("BEGIN:VCALENDAR\r\n")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&eml), 0o600);
            assert_eq!(mode(&ics), 0o600);
            assert_eq!(mode(eml.parent().unwrap()), 0o700);
            assert_eq!(mode(&cache.path().join(FOLLOW_UP_DIR)), 0o700);
        }
    }

    #[test]
    fn an_invalid_draft_stages_nothing() {
        let cache = tempfile::tempdir().unwrap();
        let mut draft = mail();
        draft.subject = "Hi\r\nBcc: x@example.invalid".into();
        assert_eq!(
            stage_mail_draft(cache.path(), &draft).unwrap_err().code(),
            "invalid_input"
        );
        assert!(!cache.path().join(FOLLOW_UP_DIR).exists());
    }

    #[test]
    fn staging_removes_only_stale_drafts() {
        let cache = tempfile::tempdir().unwrap();
        let old = stage_mail_draft(cache.path(), &mail()).unwrap();
        let fresh = stage_mail_draft(cache.path(), &mail()).unwrap();
        let note = old.parent().unwrap().join("notes.txt");
        std::fs::write(&note, "kept").unwrap();
        let day_ago = SystemTime::now() - STAGED_LIFETIME - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(day_ago)
            .unwrap();
        stage_mail_draft(cache.path(), &mail()).unwrap();
        assert!(!old.exists());
        assert!(fresh.exists());
        assert!(note.exists(), "files that are not staged drafts stay");
    }
}
