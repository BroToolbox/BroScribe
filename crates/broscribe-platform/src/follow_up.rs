//! Opening follow-up drafts (design §3.2): an unsent e-mail, a calendar
//! invite and system reminders. The core renders and validates the `.eml` and
//! `.ics` text; an implementation stages it in a private file under the cache
//! folder (`follow-up/<16 random chars>/follow-up.eml|.ics`) and hands the
//! file's path to the operating system, so no draft text or meeting title ever
//! appears in a child process's arguments or I/O errors.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub use broscribe_core::follow_up::{
    CalendarInviteDraft, EmailDraft, TaskDraft, validate_task_drafts,
};

use crate::{Error, Result, write_atomic_with_mode};

/// Cache subfolder that holds staged drafts: `follow-up/<16 letters and digits>/follow-up.<ext>`.
pub const FOLLOW_UP_DIR: &str = "follow-up";
/// Staged drafts older than this are removed the next time one is staged.
const STAGED_LIFETIME: Duration = Duration::from_secs(24 * 60 * 60);
const STAGED_FOLDER_LEN: usize = 16;
const MAIL_FILENAME: &str = "follow-up.eml";
const INVITE_FILENAME: &str = "follow-up.ics";

pub trait FollowUpLauncher: Send + Sync {
    /// Opens `draft` in the default mail client as an unsent message.
    fn open_mail_draft(&self, draft: &EmailDraft) -> Result<()>;
    /// Opens `draft` in the default calendar app.
    fn open_calendar_invite(&self, draft: &CalendarInviteDraft) -> Result<()>;
    /// Whether [`Self::create_reminders`] can write to the system reminders.
    fn supports_native_reminders(&self) -> bool;
    /// Adds tasks in order. A short count means only that prefix was added.
    /// Offer to retry just the remaining tasks, never the entire batch.
    fn create_reminders(&self, tasks: &[TaskDraft]) -> Result<usize>;
}

/// Renders `draft` and stages it as `<cache>/follow-up/<id>/follow-up.eml`.
pub fn stage_mail_draft(cache_dir: &Path, draft: &EmailDraft) -> Result<PathBuf> {
    stage(cache_dir, MAIL_FILENAME, &draft.render_eml()?)
}

/// Renders `draft` and stages it inside a caller-created private subfolder of
/// `<cache>/follow-up`.
pub fn stage_mail_draft_with_dir<F>(
    cache_dir: &Path,
    draft: &EmailDraft,
    create_folder: F,
) -> Result<PathBuf>
where
    F: FnOnce(&Path) -> Result<PathBuf>,
{
    stage_with_dir(
        cache_dir,
        MAIL_FILENAME,
        &draft.render_eml()?,
        create_folder,
    )
}

/// Renders `draft` and stages it as `<cache>/follow-up/<id>/follow-up.ics`.
pub fn stage_calendar_invite(cache_dir: &Path, draft: &CalendarInviteDraft) -> Result<PathBuf> {
    stage(cache_dir, INVITE_FILENAME, &draft.render_ics()?)
}

/// Renders `draft` and stages it inside a caller-created private subfolder of
/// `<cache>/follow-up`.
pub fn stage_calendar_invite_with_dir<F>(
    cache_dir: &Path,
    draft: &CalendarInviteDraft,
    create_folder: F,
) -> Result<PathBuf>
where
    F: FnOnce(&Path) -> Result<PathBuf>,
{
    stage_with_dir(
        cache_dir,
        INVITE_FILENAME,
        &draft.render_ics()?,
        create_folder,
    )
}

fn prepare_staging_root(cache_dir: &Path) -> Result<PathBuf> {
    let root = cache_dir.join(FOLLOW_UP_DIR);
    ensure_private_dir(&root)?;
    remove_stale(&root);
    Ok(root)
}

fn stage_in_folder(folder: &Path, filename: &str, text: &str) -> Result<PathBuf> {
    let path = folder.join(filename);
    write_atomic_with_mode(&path, text.as_bytes(), Some(0o600))?;
    Ok(path)
}

fn stage(cache_dir: &Path, filename: &str, text: &str) -> Result<PathBuf> {
    let root = prepare_staging_root(cache_dir)?;
    // A fresh folder with a random 16-character name, owner-only on Unix.
    let mut builder = tempfile::Builder::new();
    builder.prefix("").rand_bytes(STAGED_FOLDER_LEN);
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    let folder = builder.tempdir_in(&root)?;
    stage_in_folder(folder.path(), filename, text)?;
    // Keep only after the atomic write succeeds, so a failed write leaves no empty folder.
    let kept = folder.keep();
    Ok(kept.join(filename))
}

fn stage_with_dir<F>(
    cache_dir: &Path,
    filename: &str,
    text: &str,
    create_folder: F,
) -> Result<PathBuf>
where
    F: FnOnce(&Path) -> Result<PathBuf>,
{
    let root = prepare_staging_root(cache_dir)?;
    let folder = create_folder(&root)?;
    if folder.parent() != Some(root.as_path())
        || !folder.file_name().is_some_and(is_staged_folder_name)
    {
        return Err(Error::InvalidInput(
            "follow-up staging folder must be a 16-character subfolder of follow-up".into(),
        ));
    }
    let meta = std::fs::symlink_metadata(&folder).map_err(|e| Error::io_at(&folder, e))?;
    if meta.file_type().is_symlink() || crate::release_layout::is_reparse(&meta) || !meta.is_dir() {
        return Err(Error::io_at(
            &folder,
            std::io::Error::new(ErrorKind::PermissionDenied, "not a plain directory"),
        ));
    }
    match stage_in_folder(&folder, filename, text) {
        Ok(path) => Ok(path),
        Err(err) => {
            let _ = std::fs::remove_dir(&folder);
            Err(err)
        }
    }
}

/// Creates `path` (and missing parents) if absent, refuses symlinks or
/// Windows reparse points, checks ownership and tightens mode to `0700` on
/// Unix.
fn ensure_private_dir(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::io_at(parent, e))?;
    }
    let builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        let mut builder = builder;
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
    };
    match builder.create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(e) => return Err(Error::io_at(path, e)),
    }
    let meta = std::fs::symlink_metadata(path).map_err(|e| Error::io_at(path, e))?;
    if meta.file_type().is_symlink() || crate::release_layout::is_reparse(&meta) || !meta.is_dir() {
        return Err(Error::io_at(
            path,
            std::io::Error::new(ErrorKind::PermissionDenied, "not a plain directory"),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        // SAFETY: `geteuid` has no preconditions and always succeeds.
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            return Err(Error::io_at(
                path,
                std::io::Error::new(
                    ErrorKind::PermissionDenied,
                    "directory belongs to another user",
                ),
            ));
        }
        if meta.mode() & 0o077 != 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| Error::io_at(path, e))?;
        }
    }
    Ok(())
}

fn is_staged_folder_name(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|s| {
        s.len() == STAGED_FOLDER_LEN && s.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

fn is_staged_file_name(name: &std::ffi::OsStr) -> bool {
    let Some(text) = name.to_str() else {
        return false;
    };
    matches!(text, MAIL_FILENAME | INVITE_FILENAME)
        || broscribe_core::fsutil::atomic_temp_target(text)
            .is_some_and(|(target, _)| matches!(target, MAIL_FILENAME | INVITE_FILENAME))
}

fn is_stale(meta: &std::fs::Metadata) -> bool {
    meta.modified()
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age > STAGED_LIFETIME)
}

/// Best effort: removes staged files past their lifetime inside verified
/// 16-character staging folders, then removes a folder only if it is empty and
/// either had a stale draft removed or is itself past the lifetime (so a
/// concurrent staging call's brand-new empty folder is never removed). Symlinks,
/// Windows reparse points and anything else in `root` are never followed or
/// touched.
fn remove_stale(root: &Path) {
    let Ok(root_meta) = std::fs::symlink_metadata(root) else {
        return;
    };
    if root_meta.file_type().is_symlink()
        || crate::release_layout::is_reparse(&root_meta)
        || !root_meta.is_dir()
    {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if !is_staged_folder_name(&entry.file_name()) {
            continue;
        }
        let folder = entry.path();
        let Ok(folder_meta) = std::fs::symlink_metadata(&folder) else {
            continue;
        };
        if folder_meta.file_type().is_symlink()
            || crate::release_layout::is_reparse(&folder_meta)
            || !folder_meta.is_dir()
        {
            continue;
        }
        let folder_stale = is_stale(&folder_meta);
        let Ok(files) = std::fs::read_dir(&folder) else {
            continue;
        };
        let mut removed_any = false;
        for file_entry in files.flatten() {
            let name = file_entry.file_name();
            if !is_staged_file_name(&name) {
                continue;
            }
            let file = file_entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&file) else {
                continue;
            };
            if !meta.file_type().is_symlink()
                && !crate::release_layout::is_reparse(&meta)
                && meta.is_file()
                && is_stale(&meta)
                && std::fs::remove_file(&file).is_ok()
            {
                removed_any = true;
            }
        }
        if removed_any || folder_stale {
            let _ = std::fs::remove_dir(&folder);
        }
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
            title: "Confidential Acquisition".into(),
            start: Utc.with_ymd_and_hms(2026, 12, 14, 9, 0, 0).unwrap(),
            duration_minutes: 30,
            attendees: vec![],
            agenda: String::new(),
            dtstamp: Utc.with_ymd_and_hms(2026, 12, 12, 8, 0, 0).unwrap(),
        }
    }

    #[test]
    fn staged_drafts_use_fixed_names_in_a_private_folder_of_the_cache() {
        let cache = tempfile::tempdir().unwrap();
        let eml = stage_mail_draft(cache.path(), &mail()).unwrap();
        let ics = stage_calendar_invite(cache.path(), &invite()).unwrap();
        for (path, name) in [(&eml, MAIL_FILENAME), (&ics, INVITE_FILENAME)] {
            assert_eq!(path.file_name().unwrap(), name);
            let folder = path.parent().unwrap();
            assert_eq!(folder.parent().unwrap(), cache.path().join(FOLLOW_UP_DIR));
            assert!(is_staged_folder_name(folder.file_name().unwrap()));
            assert!(
                !path.to_string_lossy().contains("Confidential"),
                "staged path must never carry meeting title words: {path:?}"
            );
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
    fn staging_removes_only_stale_drafts_and_keeps_fresh_empty_dirs() {
        let cache = tempfile::tempdir().unwrap();
        let old = stage_mail_draft(cache.path(), &mail()).unwrap();
        let fresh = stage_mail_draft(cache.path(), &mail()).unwrap();
        let note = old.parent().unwrap().join("notes.txt");
        std::fs::write(&note, "kept").unwrap();
        let concurrent = cache.path().join(FOLLOW_UP_DIR).join("Ab3dE6gH9jK2mN5p");
        std::fs::create_dir(&concurrent).unwrap();
        let other_dir = cache.path().join(FOLLOW_UP_DIR).join("custom");
        std::fs::create_dir(&other_dir).unwrap();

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
        assert!(concurrent.exists(), "fresh empty staged folder stays");
        assert!(other_dir.exists(), "unrelated folder stays");
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_never_follows_symlinks_and_root_rejects_symlinks_and_tightens_mode() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let cache = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let victim = external.path().join(INVITE_FILENAME);
        std::fs::write(&victim, "external invite").unwrap();
        let day_ago = SystemTime::now() - STAGED_LIFETIME - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&victim)
            .unwrap()
            .set_modified(day_ago)
            .unwrap();

        let root = cache.path().join(FOLLOW_UP_DIR);
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        symlink(external.path(), root.join("Z0abcDEF12345678")).unwrap();

        stage_mail_draft(cache.path(), &mail()).unwrap();
        assert!(victim.exists(), "external file behind symlink must survive");
        assert_eq!(
            std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
            0o700
        );

        let bad_cache = tempfile::tempdir().unwrap();
        symlink(external.path(), bad_cache.path().join(FOLLOW_UP_DIR)).unwrap();
        assert!(stage_mail_draft(bad_cache.path(), &mail()).is_err());
        assert!(victim.exists());
    }

    #[test]
    fn cleanup_sweeps_stale_atomic_temp_files_only() {
        let cache = tempfile::tempdir().unwrap();
        let root = cache.path().join(FOLLOW_UP_DIR);
        let stale_dir = root.join("StaleTempDir1234");
        let fresh_dir = root.join("FreshTempDir1234");
        std::fs::create_dir_all(&stale_dir).unwrap();
        std::fs::create_dir_all(&fresh_dir).unwrap();

        let stale_tmp = stale_dir.join(".follow-up.eml.tmp-1234-deadbeef");
        let fresh_tmp = fresh_dir.join(".follow-up.ics.tmp-1234-deadbeef");
        let unrelated_tmp = fresh_dir.join(".other.tmp-1234-deadbeef");
        std::fs::write(&stale_tmp, "interrupted eml").unwrap();
        std::fs::write(&fresh_tmp, "in-progress ics").unwrap();
        std::fs::write(&unrelated_tmp, "unrelated").unwrap();

        let day_ago = SystemTime::now() - STAGED_LIFETIME - Duration::from_secs(60);
        for target in [&stale_tmp, &unrelated_tmp] {
            std::fs::File::options()
                .write(true)
                .open(target)
                .unwrap()
                .set_modified(day_ago)
                .unwrap();
        }

        stage_mail_draft(cache.path(), &mail()).unwrap();
        assert!(!stale_tmp.exists(), "stale interrupted draft temp is swept");
        assert!(!stale_dir.exists(), "emptied stale draft folder is removed");
        assert!(fresh_tmp.exists(), "fresh temp draft stays");
        assert!(unrelated_tmp.exists(), "unrelated stale temp file stays");
    }

    #[test]
    fn custom_folder_staging_isolates_and_validates_target_folder() {
        let cache = tempfile::tempdir().unwrap();
        let path = stage_mail_draft_with_dir(cache.path(), &mail(), |root| {
            let folder = root.join("CustomFolder1234");
            std::fs::create_dir(&folder)?;
            Ok(folder)
        })
        .unwrap();
        assert_eq!(path.file_name().unwrap(), MAIL_FILENAME);
        assert_eq!(
            path.parent().unwrap().file_name().unwrap(),
            "CustomFolder1234"
        );

        let wrong_name = stage_calendar_invite_with_dir(cache.path(), &invite(), |root| {
            let folder = root.join("bad");
            std::fs::create_dir(&folder)?;
            Ok(folder)
        });
        assert_eq!(wrong_name.unwrap_err().code(), "invalid_input");

        let outside = tempfile::tempdir().unwrap();
        let wrong_parent = stage_mail_draft_with_dir(cache.path(), &mail(), |_| {
            let folder = outside.path().join("ValidName1234567");
            std::fs::create_dir(&folder)?;
            Ok(folder)
        });
        assert_eq!(wrong_parent.unwrap_err().code(), "invalid_input");
    }
}
