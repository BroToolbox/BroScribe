//! Atomic file writes: temp file in the same folder, fsync, rename, fsync folder.
//!
//! Temporary files are named `.<target>.tmp-<pid>-<8 hex>` beside their
//! target; [`atomic_temp_target`] recognises exactly that form, so
//! [`orphan_temps`] selects (and [`sweep_orphan_temps`] removes) only files
//! these writes left behind.

use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write as _};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Serialize;

use crate::process::ProcessProbe;
use crate::{Error, Result};

const TEMP_MARK: &str = ".tmp-";
const TEMP_HEX: usize = 8;

/// Configures an [`OpenOptions`] for an append-and-rollback journal file.
///
/// On Unix (`#[cfg(not(windows))]`), `O_RDWR | O_APPEND` keeps every write atomic at the
/// current EOF (never overwriting a concurrent writer's bytes) while still allowing
/// `File::set_len` (`ftruncate`) rollback. On Windows (`#[cfg(windows)]`), `File::set_len`
/// requires `FILE_WRITE_DATA` (`write(true)`), and `File::lock` is mandatory.
pub fn open_options_append_rollback() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(not(windows))]
    {
        options.read(true).append(true);
    }
    #[cfg(windows)]
    {
        options.read(true).write(true);
    }
    options
}

/// The canonical path, so symlink aliases, `.`/`..` and trailing separators
/// name one folder. A folder that does not exist yet (daemon first start, a
/// client racing it) resolves its nearest existing ancestor and appends the
/// rest, so the result is the same before and after the folder is created.
pub fn stable_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut missing = Vec::new();
    let mut existing = absolute.as_path();
    let base = loop {
        if let Ok(canonical) = existing.canonicalize() {
            break canonical;
        }
        match (existing.parent(), existing.components().next_back()) {
            (Some(parent), Some(last)) => {
                missing.push(last);
                existing = parent;
            }
            _ => return absolute,
        }
    };
    missing
        .into_iter()
        .rev()
        .fold(base, |mut resolved, component| {
            match component {
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::Normal(name) => resolved.push(name),
                _ => {}
            }
            resolved
        })
}

/// Creates a private anonymous temporary file in `dir` before any sensitive
/// bytes are written to it.
///
/// On Unix the file is created with mode `0o600` (`O_EXCL`), explicitly
/// unlinked, and verified via `fstat` (`nlink() == 0`) before returning so
/// an unlink failure or filesystem that denies deletion aborts before any
/// bytes are written to disk.
///
/// On Windows this delegates to `tempfile::tempfile_in(dir)` (a
/// `FILE_FLAG_DELETE_ON_CLOSE` file, which remains visible in `dir` until
/// its handle closes).
pub fn create_anonymous_private_file(dir: &Path) -> Result<File> {
    #[cfg(unix)]
    {
        create_anonymous_private_file_unix(dir, |p| fs::remove_file(p))
    }
    #[cfg(not(unix))]
    {
        tempfile::tempfile_in(dir).map_err(|e| Error::io_at(dir, e))
    }
}

#[cfg(unix)]
fn create_anonymous_private_file_unix(
    dir: &Path,
    unlink: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<File> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};

    let mut created = None;
    for _ in 0..16 {
        let name = format!(
            ".broscribe-anon-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        );
        let tmp = dir.join(name);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true).mode(0o600);
        match options.open(&tmp) {
            Ok(file) => {
                created = Some((tmp, file));
                break;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(Error::io_at(dir, e)),
        }
    }
    let (tmp, file) = created.ok_or_else(|| {
        Error::io_at(
            dir,
            io::Error::new(
                ErrorKind::AlreadyExists,
                "exhausted attempts creating anonymous temporary file",
            ),
        )
    })?;
    if let Err(e) = file.set_permissions(fs::Permissions::from_mode(0o600)) {
        let _ = fs::remove_file(&tmp);
        return Err(Error::io_at(&tmp, e));
    }
    if let Err(e) = unlink(&tmp) {
        return Err(Error::io_at(&tmp, e));
    }
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            return Err(Error::io_at(&tmp, e));
        }
    };
    if meta.nlink() != 0 {
        let _ = fs::remove_file(&tmp);
        return Err(Error::io_at(
            &tmp,
            io::Error::other(format!(
                "temporary file still has {} link(s) after unlink",
                meta.nlink()
            )),
        ));
    }
    Ok(file)
}

/// Replaces `path` with `bytes` so readers see either the old or the new file.
/// The parent folder must exist.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic_with_mode(path, bytes, None)
}

/// [`write_atomic`] with the new file created with Unix permission bits
/// `mode` (e.g. `0o600` for files that hold a transcript); `None` keeps the
/// process default. The mode is set when the temporary file is created, so
/// the content is never readable with wider permissions. The requested mode
/// is restored on the open file if umask removed any of its bits. Ignored on
/// platforms without Unix permissions.
pub fn write_atomic_with_mode(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    replace(path, bytes, mode, true, None, || Ok(true))
}

/// Replaces `path` with `bytes`, setting `*published = true` once the new
/// file is in place (before the durability folder sync runs).
pub fn write_atomic_tracked(path: &Path, bytes: &[u8], published: &mut bool) -> Result<()> {
    write_atomic_tracked_with_mode(path, bytes, None, published)
}

pub(crate) fn write_atomic_tracked_with_mode(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    published: &mut bool,
) -> Result<()> {
    replace_tracked(path, bytes, mode, published, || Ok(true))
}

/// Checks the destination at publication time. A missing destination is
/// published without clobbering a file that appears after the check.
pub fn write_atomic_checked(
    path: &Path,
    bytes: &[u8],
    replace_existing: impl FnMut() -> Result<bool>,
) -> Result<()> {
    replace(path, bytes, None, true, None, replace_existing)
}

/// [`write_atomic_checked`] that also records whether the destination file
/// was published (or may exist after an unverified rollback) before any
/// post-publish folder sync error.
pub(crate) fn write_atomic_checked_tracked(
    path: &Path,
    bytes: &[u8],
    published: &mut bool,
    replace_existing: impl FnMut() -> Result<bool>,
) -> Result<()> {
    replace_tracked(path, bytes, None, published, replace_existing)
}

fn replace_tracked(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    published: &mut bool,
    replace_existing: impl FnMut() -> Result<bool>,
) -> Result<()> {
    let mut published_id = None;
    let res = replace(
        path,
        bytes,
        mode,
        true,
        Some(&mut published_id),
        replace_existing,
    );
    *published |= published_id.is_some();
    res
}

/// [`write_atomic_checked`] with Unix permission bits `mode` (e.g. `0o600`).
pub fn write_atomic_checked_with_mode(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    replace_existing: impl FnMut() -> Result<bool>,
) -> Result<()> {
    replace(path, bytes, mode, true, None, replace_existing)
}

/// [`write_atomic_checked_with_mode`] that also records publication in `published`
/// (`Some(created_id)` once the new file is in place, before the durability folder
/// sync runs; `created_id` is `Some` for exclusive creation).
pub(crate) fn write_atomic_checked_tracked_with_mode(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    published: &mut Option<Option<crate::cleanup::FileIdentity>>,
    replace_existing: impl FnMut() -> Result<bool>,
) -> Result<()> {
    replace(path, bytes, mode, true, Some(published), replace_existing)
}

/// [`write_atomic`] whose rename is not made durable: the new content is
/// synced before the rename, so a crash leaves the old or the new file whole,
/// but after a power loss the old one may come back. For records where the
/// previous version is as good after a crash (lease renewals).
pub(crate) fn write_atomic_volatile(path: &Path, bytes: &[u8]) -> Result<()> {
    replace(path, bytes, None, false, None, || Ok(true))
}

#[cfg(any(
    test,
    feature = "test-support",
    all(debug_assertions, feature = "test-no-fsync")
))]
thread_local! {
    pub(crate) static FAIL_DIR_SYNC_FOR: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
    pub(crate) static FAIL_RENAME_FOR: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
    static FORCE_COPY_FOR: std::cell::Cell<Option<&'static str>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn force_copy_fallback_for(file_name: Option<&'static str>) {
    FORCE_COPY_FOR.set(file_name);
}

/// Test hook: fail the next post-rename directory sync for `file_name` on the
/// current thread (only active in tests / `test-support` / debug `test-no-fsync` builds).
#[doc(hidden)]
#[cfg(any(
    test,
    feature = "test-support",
    all(debug_assertions, feature = "test-no-fsync")
))]
pub fn fail_next_dir_sync_for(file_name: Option<&'static str>) {
    FAIL_DIR_SYNC_FOR.set(file_name);
}

/// Test hook: fail the next atomic publication before rename/link for `file_name`
/// on the current thread (only active in tests / `test-support` / debug `test-no-fsync` builds).
#[doc(hidden)]
#[cfg(any(
    test,
    feature = "test-support",
    all(debug_assertions, feature = "test-no-fsync")
))]
pub fn fail_next_rename_for(file_name: Option<&'static str>) {
    FAIL_RENAME_FOR.set(file_name);
}

fn replace(
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    durable: bool,
    published_out: Option<&mut Option<Option<crate::cleanup::FileIdentity>>>,
    mut replace_existing: impl FnMut() -> Result<bool>,
) -> Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .ok_or_else(|| Error::InvalidInput(format!("not a file path: {}", path.display())))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(
        "{TEMP_MARK}{}-{:0width$x}",
        std::process::id(),
        rand::random::<u32>(),
        width = TEMP_HEX
    ));
    let tmp = dir.join(tmp_name);

    // Only a temp file this call created is ever removed again.
    let mut created = false;
    let mut write = || -> io::Result<File> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        let mut f = options.open(&tmp)?;
        created = true;
        #[cfg(unix)]
        if let Some(mode) = mode {
            use std::os::unix::fs::PermissionsExt as _;
            f.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        f.write_all(bytes)?;
        sync_file(&f)?;
        Ok(f)
    };
    let io = |error| Error::io_at(path, error);
    let mut destination_may_exist = false;
    let published = write().map_err(io).and_then(|file| {
        #[cfg(windows)]
        let delays = [Some(10u64), Some(20), Some(40), Some(80), None];
        #[cfg(not(windows))]
        let delays: [Option<u64>; 1] = [None];

        let mut file = Some(file);
        for delay_ms in delays {
            // Revalidate before every attempt (including each Windows busy retry) so a file
            // changed during a retry delay is never overwritten under stale permission.
            let should_replace = replace_existing()?;
            #[cfg(any(
                test,
                feature = "test-support",
                all(debug_assertions, feature = "test-no-fsync")
            ))]
            if FAIL_RENAME_FOR
                .get()
                .is_some_and(|want| path.file_name().and_then(|n| n.to_str()) == Some(want))
            {
                FAIL_RENAME_FOR.set(None);
                return Err(Error::io_at(
                    path,
                    io::Error::other("injected pre-rename publication error"),
                ));
            }
            if should_replace {
                // Close our temp handle before rename to avoid Windows AV/SMB sharing errors.
                drop(file.take());
                match fs::rename(&tmp, path) {
                    Ok(()) => {
                        destination_may_exist = true;
                        return Ok(None);
                    }
                    Err(err)
                        if cfg!(windows)
                            && matches!(err.raw_os_error(), Some(5 | 32))
                            && let Some(ms) = delay_ms =>
                    {
                        std::thread::sleep(Duration::from_millis(ms));
                        continue;
                    }
                    Err(err) => return Err(io(err)),
                }
            } else {
                let mut f = match file.take() {
                    Some(f) => f,
                    None => File::open(&tmp).map_err(io)?,
                };
                #[cfg(test)]
                let link_result = if FORCE_COPY_FOR
                    .get()
                    .is_some_and(|want| path.file_name().and_then(|n| n.to_str()) == Some(want))
                {
                    FORCE_COPY_FOR.set(None);
                    Err(io::Error::from(ErrorKind::Unsupported))
                } else {
                    fs::hard_link(&tmp, path)
                };
                #[cfg(not(test))]
                let link_result = fs::hard_link(&tmp, path);
                let id = publish_new_file_tracked_identity(
                    path,
                    &mut f,
                    link_result,
                    &mut destination_may_exist,
                )?;
                drop(f);
                let _ = fs::remove_file(&tmp);
                return Ok(id);
            }
        }
        unreachable!()
    });
    let created_id = match published {
        Ok(id) => id,
        Err(e) => {
            if destination_may_exist && let Some(slot) = published_out {
                *slot = Some(None);
            }
            if created {
                let _ = fs::remove_file(&tmp);
            }
            return Err(e);
        }
    };
    if let Some(slot) = published_out {
        *slot = Some(created_id);
    }
    if durable {
        #[cfg(any(
            test,
            feature = "test-support",
            all(debug_assertions, feature = "test-no-fsync")
        ))]
        if FAIL_DIR_SYNC_FOR
            .get()
            .is_some_and(|want| path.file_name().and_then(|n| n.to_str()) == Some(want))
        {
            FAIL_DIR_SYNC_FOR.set(None);
            return Err(Error::io_at(
                dir,
                io::Error::other("injected post-rename directory sync error"),
            ));
        }
        sync_dir(dir)?;
    }
    Ok(())
}

type PublishedOutputObserver =
    Box<dyn FnMut(&Path, crate::cleanup::FileIdentity, crate::ledger::Mark) -> Result<()>>;

thread_local! {
    static PUBLISHED_OUTPUT_OBSERVER: std::cell::RefCell<Option<PublishedOutputObserver>> =
        const { std::cell::RefCell::new(None) };
}

/// Restores the previous thread-local published-output observer on drop.
pub struct OutputObserverGuard {
    previous: Option<PublishedOutputObserver>,
}

impl Drop for OutputObserverGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        PUBLISHED_OUTPUT_OBSERVER.with(|slot| {
            *slot.borrow_mut() = previous;
        });
    }
}

/// Registers a thread-local observer notified right when an encoder publishes
/// a new output file via [`publish_new_file`] or [`note_published_output`], so
/// callers can durably record the file's real [`crate::cleanup::FileIdentity`]
/// and content [`crate::ledger::Mark`] before the encoder returns.
pub fn observe_published_output(
    observer: impl FnMut(&Path, crate::cleanup::FileIdentity, crate::ledger::Mark) -> Result<()>
    + 'static,
) -> OutputObserverGuard {
    let previous =
        PUBLISHED_OUTPUT_OBSERVER.with(|slot| slot.borrow_mut().replace(Box::new(observer)));
    OutputObserverGuard { previous }
}

/// Notifies any active [`observe_published_output`] observer with the real
/// [`crate::cleanup::FileIdentity`] and full-file [`crate::ledger::Mark::FullFile`]
/// read from the opened output handle `file`. No-op when no observer is active.
pub fn note_published_output(path: &Path, file: &mut File) -> Result<()> {
    let observer = PUBLISHED_OUTPUT_OBSERVER.with(|slot| slot.borrow_mut().take());
    let Some(observer) = observer else {
        return Ok(());
    };
    struct Restore(Option<PublishedOutputObserver>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(obs) = self.0.take() {
                PUBLISHED_OUTPUT_OBSERVER.with(|slot| {
                    *slot.borrow_mut() = Some(obs);
                });
            }
        }
    }
    let mut restore = Restore(Some(observer));
    let identity =
        crate::cleanup::FileIdentity::from_file(file).map_err(|e| Error::io_at(path, e))?;
    let mark = crate::ledger::full_handle_mark(path, file)?;
    let res = restore.0.as_mut().expect("observer present")(path, identity, mark);
    drop(restore);
    res
}

/// Finishes an exclusive link or rename attempt, copying the synced scratch
/// handle into an exclusive destination when that operation is unsupported.
/// The caller owns scratch cleanup and any destination directory sync.
pub fn publish_new_file(path: &Path, file: &mut File, published: io::Result<()>) -> Result<()> {
    let mut destination_may_exist = false;
    let id = publish_new_file_tracked_identity(path, file, published, &mut destination_may_exist)?;
    let has_observer = PUBLISHED_OUTPUT_OBSERVER.with(|slot| slot.borrow().is_some());
    if has_observer {
        let expected_id = id.ok_or_else(|| {
            Error::InvalidInput(format!(
                "{} could not verify published file identity",
                path.display()
            ))
        })?;
        if crate::cleanup::FileIdentity::from_file(file).ok() == Some(expected_id) {
            note_published_output(path, file)?;
        } else {
            let meta = fs::symlink_metadata(path).map_err(|e| Error::io_at(path, e))?;
            if !meta.file_type().is_file() {
                return Err(Error::InvalidInput(format!(
                    "{} changed immediately after publication; it stays in place",
                    path.display()
                )));
            }
            let mut copied = File::open(path).map_err(|e| Error::io_at(path, e))?;
            if crate::cleanup::FileIdentity::from_file(&copied).ok() != Some(expected_id) {
                return Err(Error::InvalidInput(format!(
                    "{} changed immediately after publication; it stays in place",
                    path.display()
                )));
            }
            note_published_output(path, &mut copied)?;
        }
    }
    Ok(())
}

fn publish_new_file_tracked_identity(
    path: &Path,
    file: &mut File,
    published: io::Result<()>,
    destination_may_exist: &mut bool,
) -> Result<Option<crate::cleanup::FileIdentity>> {
    let result = match published {
        Ok(()) => {
            *destination_may_exist = true;
            Ok(crate::cleanup::FileIdentity::from_file(file).ok())
        }
        Err(error) if publication_needs_copy(&error) => {
            crate::cleanup::copy_exclusive_tracked(path, file, destination_may_exist).map(Some)
        }
        Err(error) => Err(error),
    };
    result.map_err(|error| match error.kind() {
        ErrorKind::AlreadyExists => Error::AlreadyExists(path.display().to_string()),
        _ => Error::io_at(path, error),
    })
}

pub(crate) fn publication_needs_copy(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        ErrorKind::Unsupported | ErrorKind::PermissionDenied | ErrorKind::CrossesDevices
    ) {
        return true;
    }
    #[cfg(unix)]
    {
        let errno = error.raw_os_error();
        errno == Some(libc::ENOTSUP) || errno == Some(libc::EOPNOTSUPP)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED};
        matches!(
            error.raw_os_error().map(|code| code as u32),
            Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED)
        )
    }
}

/// Flushes `file` to durable storage; skipped under the dev-only
/// `test-no-fsync` feature so tests do not stall on macOS `F_FULLFSYNC`.
#[inline]
pub fn sync_file(file: &File) -> io::Result<()> {
    #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
    {
        let _ = file;
        Ok(())
    }
    #[cfg(not(any(test, all(debug_assertions, feature = "test-no-fsync"))))]
    {
        file.sync_all()
    }
}

/// Flushes `file` data to durable storage (`File::sync_data`); skipped under
/// the dev-only `test-no-fsync` feature.
#[inline]
pub fn sync_file_data(file: &File) -> io::Result<()> {
    #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
    {
        let _ = file;
        Ok(())
    }
    #[cfg(not(any(test, all(debug_assertions, feature = "test-no-fsync"))))]
    {
        file.sync_data()
    }
}

/// Creates `dir` and its missing parents for this user only (0700 on Unix),
/// and closes `dir` itself to others when it was already there. On Unix a link
/// in its place is refused.
pub fn create_private_dirs(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(dir)?;
        make_private_dir(dir)
    }
    #[cfg(not(unix))]
    builder.create(dir)
}

/// Takes the rights of others on the existing folder `dir` away and gives none,
/// through its own handle: a link is refused and what it names keeps its mode.
#[cfg(unix)]
pub(crate) fn make_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ENOTDIR | libc::ELOOP) => {
                io::Error::new(ErrorKind::PermissionDenied, "is not a plain folder")
            }
            _ => e,
        })?;
    let mode = dir.metadata()?.permissions().mode();
    if mode & 0o077 != 0 {
        dir.set_permissions(fs::Permissions::from_mode(mode & 0o700))?;
    }
    Ok(())
}

/// Syncs folder entries where the platform supports it. Unix filesystems
/// that refuse directory fsync are tolerated; other sync errors propagate.
/// Windows has no directory-fsync operation here. Callers must sync file
/// contents separately; this does not promise directory-entry persistence
/// through power loss on platforms that cannot perform the directory sync.
pub fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(any(
        test,
        feature = "test-support",
        all(debug_assertions, feature = "test-no-fsync")
    ))]
    if FAIL_DIR_SYNC_FOR
        .get()
        .is_some_and(|want| dir.file_name().and_then(|n| n.to_str()) == Some(want))
    {
        FAIL_DIR_SYNC_FOR.set(None);
        return Err(Error::io_at(
            dir,
            io::Error::other("injected directory sync error"),
        ));
    }
    #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
    {
        let _ = dir;
        Ok(())
    }
    #[cfg(all(unix, not(any(test, all(debug_assertions, feature = "test-no-fsync")))))]
    {
        let refused = |e: &std::io::Error| {
            matches!(
                e.kind(),
                ErrorKind::Unsupported | ErrorKind::InvalidInput | ErrorKind::PermissionDenied
            )
        };
        match File::open(dir).and_then(|d| d.sync_all()) {
            Ok(()) => Ok(()),
            Err(e) if refused(&e) => Ok(()),
            Err(e) => Err(Error::io_at(dir, e)),
        }
    }
    #[cfg(all(
        not(unix),
        not(any(test, all(debug_assertions, feature = "test-no-fsync")))
    ))]
    {
        let _ = dir;
        Ok(())
    }
}

/// Creates folder `dir` and missing ancestors, requesting a parent sync for
/// each new folder through [`sync_dir`]. Directory-entry durability has that
/// function's platform limits. Returns whether `dir` was created.
pub fn create_dir_durable(dir: &Path) -> Result<bool> {
    let mut missing: Vec<PathBuf> = Vec::new();
    let mut cur = Some(dir);
    while let Some(p) = cur.filter(|p| !p.as_os_str().is_empty()) {
        match fs::symlink_metadata(p) {
            Ok(_) => break,
            Err(e) if e.kind() == ErrorKind::NotFound => missing.push(p.to_path_buf()),
            Err(e) => return Err(Error::io_at(p, e)),
        }
        cur = p.parent();
    }
    if missing.is_empty() {
        return Ok(false);
    }
    fs::create_dir_all(dir).map_err(|e| Error::io_at(dir, e))?;
    // Deepest first: each new folder's entry lives in its parent.
    for created in &missing {
        if let Some(parent) = created.parent().filter(|p| !p.as_os_str().is_empty()) {
            sync_dir(parent)?;
        }
    }
    Ok(true)
}

/// Pretty JSON with a trailing newline, written atomically.
pub fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    write_atomic(path, &json_bytes(path, value)?)
}

/// [`write_json_atomic`] that sets `*published = true` once the new file is
/// in place (before the durability folder sync runs).
pub(crate) fn write_json_atomic_tracked<T: Serialize + ?Sized>(
    path: &Path,
    value: &T,
    published: &mut bool,
) -> Result<()> {
    write_atomic_tracked(path, &json_bytes(path, value)?, published)
}

/// The bytes [`write_json_atomic`] writes for `value` at `path`.
pub fn json_bytes<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| Error::Internal(format!("serialising {}: {e}", path.display())))?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Reads and parses a JSON file; a missing file is `Error::NotFound`.
pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(Error::NotFound(path.display().to_string()));
        }
        Err(e) => return Err(Error::io_at(path, e)),
    };
    serde_json::from_slice(&bytes).map_err(|e| Error::Schema(format!("{}: {e}", path.display())))
}

/// The target file name and writer process ID of a temporary file the
/// atomic writes above create (`.<target>.tmp-<pid>-<8 lowercase hex>`);
/// `None` for any other name.
pub fn atomic_temp_target(file_name: &str) -> Option<(&str, u32)> {
    let rest = file_name.strip_prefix('.')?;
    let (target, tail) = rest.rsplit_once(TEMP_MARK)?;
    let (pid, hex) = tail.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if target.is_empty()
        || !digits(pid)
        || hex.len() != TEMP_HEX
        || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    Some((target, pid.parse().ok()?))
}

/// The temporary files of interrupted atomic writes directly in `dir` (not
/// below it), read only: regular files whose name [`atomic_temp_target`]
/// accepts, written by a process other than this one that is no longer
/// alive, and last modified at least `min_age` ago (a library on a shared
/// folder may hold another machine's write in progress). Sorted; a missing
/// `dir` has none. The one rule [`sweep_orphan_temps`] removes by.
pub fn orphan_temps(
    dir: &Path,
    probe: &dyn ProcessProbe,
    min_age: Duration,
) -> Result<Vec<PathBuf>> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io_at(dir, e)),
    }
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io_at(dir, e)),
    };
    let me = probe.current_pid();
    let now = SystemTime::now();
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| Error::io_at(dir, e))?;
        let name = entry.file_name();
        let Some((_, pid)) = name.to_str().and_then(atomic_temp_target) else {
            continue;
        };
        if pid == me || probe.is_alive(pid) {
            continue;
        }
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(Error::io_at(&path, e)),
        };
        let old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= min_age);
        if meta.file_type().is_file() && old {
            out.push(path);
        }
    }
    out.sort();
    Ok(out)
}

/// Removes the files [`orphan_temps`] selects in `dir`; returns how many
/// were removed. Run it under the lock that guards the writes into `dir`.
pub fn sweep_orphan_temps(
    dir: &Path,
    probe: &dyn ProcessProbe,
    min_age: Duration,
) -> Result<usize> {
    let mut removed = 0;
    for path in orphan_temps(dir, probe, min_age)? {
        match fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io_at(&path, e)),
        }
    }
    Ok(removed)
}

/// Total bytes of regular files under a directory, without following symlinks.
/// Vanished entries or subdirectories beneath `path` are skipped so concurrent
/// changes do not fail the walk.
pub fn directory_bytes(path: &Path) -> std::io::Result<u64> {
    let mut total = 0_u64;
    let mut dirs = vec![(path.to_owned(), true)];
    while let Some((dir, is_root)) = dirs.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if !is_root && e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if kind.is_dir() {
                dirs.push((entry.path(), false));
            } else if kind.is_file() {
                let meta = match entry.metadata() {
                    Ok(meta) => meta,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

/// Library files by kind, from one walk that skips links reported by `skip_link`
/// (avoiding cycles; may traverse nested directories on the same filesystem).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LibraryBreakdown {
    /// Every file under the library root (the pre-breakdown `library_bytes`).
    pub all_bytes: u64,
    pub audio_bytes: u64,
    /// Meeting records, transcripts and notes inside the meeting folders
    /// (`YYYY/MM/<meeting>`), and the index.
    pub transcripts_bytes: u64,
    /// Files of the models folder when it sits inside the library.
    pub nested_models_bytes: u64,
    /// The models folder is inside the library: the walk counted it.
    pub models_nested: bool,
    /// Each folder in a month folder that holds audio, from the library root,
    /// with its bytes. A recording kept outside the library counts nothing.
    pub meeting_audio: Vec<(PathBuf, u64)>,
}

impl LibraryBreakdown {
    /// The library's own files: everything but a nested models folder.
    pub fn library_total_bytes(&self) -> u64 {
        self.all_bytes.saturating_sub(self.nested_models_bytes)
    }

    /// What is neither audio nor transcripts (people records, the queue,
    /// anything else); the three always sum to [`Self::library_total_bytes`].
    pub fn other_bytes(&self) -> u64 {
        self.library_total_bytes()
            .saturating_sub(self.audio_bytes)
            .saturating_sub(self.transcripts_bytes)
    }
}

const AUDIO_EXTENSIONS: &[&str] = &[
    "aac", "aif", "aiff", "caf", "f32", "flac", "m4a", "m4v", "mkv", "mov", "mp3", "mp4", "oga",
    "ogg", "opus", "pcm", "raw", "wav", "webm", "wma",
];
const TRANSCRIPT_EXTENSIONS: &[&str] = &["csv", "json", "jsonl", "md", "srt", "txt", "vtt"];

/// Where a folder sits in the library, inherited by everything below it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BreakdownArea {
    Root,
    Index,
    /// A year folder (`YYYY`). Only 2-digit month subfolders beneath it hold meetings.
    Year,
    /// A month folder (`YYYY/MM`) and its `<meeting>` subfolders.
    Meetings,
    Models,
    Other,
}

fn is_ascii_digits(name: &std::ffi::OsStr, len: usize) -> bool {
    name.to_str()
        .is_some_and(|s| s.len() == len && s.bytes().all(|b| b.is_ascii_digit()))
}

/// One walk of `root` sorting regular files by kind. A file or folder that
/// disappears during the walk is skipped; `cancelled` runs once per folder.
pub fn library_breakdown(
    root: &Path,
    models: &Path,
    skip_link: &dyn Fn(&fs::Metadata) -> bool,
    cancelled: &mut dyn FnMut() -> Result<()>,
) -> Result<LibraryBreakdown> {
    // Normalized once; the walk descends from the normalized root, so each
    // folder compares as is.
    let root = stable_path(root);
    let models = stable_path(models);
    let mut out = LibraryBreakdown::default();
    let root_is_models = root == models;
    if root_is_models {
        out.models_nested = true;
    }
    let mut dirs = vec![(
        root.clone(),
        if root_is_models {
            BreakdownArea::Models
        } else {
            BreakdownArea::Root
        },
        None,
    )];
    while let Some((dir, area, meeting)) = dirs.pop() {
        cancelled()?;
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound && dir != root => continue,
            Err(e) => return Err(Error::io_at(&dir, e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| Error::io_at(&dir, e))?;
            let path = entry.path();
            // Never traverses a link: lstat on Unix, the entry's own
            // attributes on Windows.
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::io_at(&path, e)),
            };
            if skip_link(&meta) {
                continue;
            }
            if meta.is_dir() {
                let name = entry.file_name();
                let child = if area == BreakdownArea::Models || path == models {
                    out.models_nested = true;
                    BreakdownArea::Models
                } else {
                    match area {
                        BreakdownArea::Root => {
                            if name == crate::paths::INDEX_DIR {
                                BreakdownArea::Index
                            } else if is_ascii_digits(&name, 4) {
                                BreakdownArea::Year
                            } else {
                                BreakdownArea::Other
                            }
                        }
                        BreakdownArea::Year => {
                            if is_ascii_digits(&name, 2) {
                                BreakdownArea::Meetings
                            } else {
                                BreakdownArea::Other
                            }
                        }
                        BreakdownArea::Index
                        | BreakdownArea::Meetings
                        | BreakdownArea::Models
                        | BreakdownArea::Other => area,
                    }
                };
                let mut meeting = meeting;
                if meeting.is_none()
                    && area == BreakdownArea::Meetings
                    && child == BreakdownArea::Meetings
                {
                    meeting = Some(out.meeting_audio.len());
                    let relative = path.strip_prefix(&root).unwrap_or(&path);
                    out.meeting_audio.push((relative.to_owned(), 0));
                }
                dirs.push((path, child, meeting));
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            let bytes = meta.len();
            out.all_bytes = out.all_bytes.saturating_add(bytes);
            let extension = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            let slot = if area == BreakdownArea::Models {
                &mut out.nested_models_bytes
            } else if area == BreakdownArea::Index
                || (area == BreakdownArea::Meetings
                    && TRANSCRIPT_EXTENSIONS.contains(&extension.as_str()))
            {
                &mut out.transcripts_bytes
            } else if AUDIO_EXTENSIONS.contains(&extension.as_str()) {
                if let Some(ix) = meeting {
                    let (_, audio) = &mut out.meeting_audio[ix];
                    *audio = audio.saturating_add(bytes);
                }
                &mut out.audio_bytes
            } else {
                continue;
            };
            *slot = slot.saturating_add(bytes);
        }
    }
    out.meeting_audio.retain(|(_, audio)| *audio > 0);
    Ok(out)
}

/// Total regular-file bytes in `models` when it sits outside the library.
/// Returns `Ok(Some(0))` when `models` does not exist, `Ok(None)` when
/// `models` itself is skipped by `skip_link` or is not a directory, and skips
/// any descendant matching `exclude` (such as a library nested inside `models`).
/// Skips links and entries that disappear mid-walk, and checks `cancelled`
/// once per folder.
pub fn models_dir_bytes(
    models: &Path,
    exclude: Option<&Path>,
    skip_link: &dyn Fn(&fs::Metadata) -> bool,
    cancelled: &mut dyn FnMut() -> Result<()>,
) -> Result<Option<u64>> {
    let root_meta = match fs::symlink_metadata(models) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Some(0)),
        Err(e) => return Err(Error::io_at(models, e)),
    };
    if skip_link(&root_meta) || !root_meta.is_dir() {
        return Ok(None);
    }
    let models = stable_path(models);
    let exclude = exclude.map(stable_path);
    if exclude.as_deref() == Some(models.as_path()) {
        return Ok(Some(0));
    }
    let mut total = 0_u64;
    let mut dirs = vec![models];
    while let Some(dir) = dirs.pop() {
        cancelled()?;
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(Error::io_at(&dir, e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| Error::io_at(&dir, e))?;
            let path = entry.path();
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(Error::io_at(&path, e)),
            };
            if skip_link(&meta) {
                continue;
            }
            if meta.is_dir() {
                if exclude.as_deref() != Some(path.as_path()) {
                    dirs.push(path);
                }
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(Some(total))
}

/// The example audio inside an installed ASR model folder: the Parakeet
/// archive's `…/test_wavs/en.wav` (else the first WAV there), or a WAV the
/// registry installs next to the model file (Whisper's pinned example).
pub fn find_sample_wav(model_dir: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path, depth: u8) -> Option<PathBuf> {
        let test = dir.join("test_wavs");
        if test.is_dir() {
            let en = test.join("en.wav");
            if en.is_file() {
                return Some(en);
            }
            let mut wavs: Vec<PathBuf> = std::fs::read_dir(&test)
                .ok()?
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("wav"))
                })
                .collect();
            wavs.sort();
            if let Some(first) = wavs.into_iter().next() {
                return Some(first);
            }
        }
        if depth == 0 {
            return None;
        }
        let mut subdirs: Vec<PathBuf> = std::fs::read_dir(dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        subdirs.sort();
        subdirs.into_iter().find_map(|d| walk(&d, depth - 1))
    }
    walk(model_dir, 2).or_else(|| {
        let mut wavs: Vec<PathBuf> = std::fs::read_dir(model_dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("wav")))
            .collect();
        wavs.sort();
        wavs.into_iter().next()
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn sample_wav_ignores_directories_with_wav_extensions() {
        let model = tempfile::tempdir().unwrap();
        let samples = model.path().join("test_wavs");
        std::fs::create_dir_all(samples.join("a.wav")).unwrap();
        let clip = samples.join("b.WAV");
        std::fs::write(&clip, b"sample").unwrap();
        assert_eq!(super::find_sample_wav(model.path()), Some(clip));
    }

    #[test]
    fn unsupported_hard_link_copies_exclusively() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("generated.tmp");
        let path = dir.path().join("generated.json");
        let mut file = File::create_new(&temp).unwrap();
        file.write_all(b"verified bytes").unwrap();
        file.sync_all().unwrap();

        let unsupported = || Err(ErrorKind::Unsupported.into());
        publish_new_file(&path, &mut file, unsupported()).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"verified bytes");

        fs::write(&path, b"existing bytes").unwrap();
        assert!(matches!(
            publish_new_file(&path, &mut file, unsupported()),
            Err(Error::AlreadyExists(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), b"existing bytes");
    }

    use super::*;

    struct Probe {
        me: u32,
        alive: Vec<u32>,
    }

    impl ProcessProbe for Probe {
        fn is_alive(&self, pid: u32) -> bool {
            pid == self.me || self.alive.contains(&pid)
        }
        fn current_pid(&self) -> u32 {
            self.me
        }
    }

    #[test]
    fn atomic_write_replaces_and_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.json");
        write_atomic(&p, b"one").unwrap();
        write_atomic(&p, b"two").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        write_atomic_volatile(&p, b"three").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"three");
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("a.json")]);

        write_json_atomic(&p, &serde_json::json!({"k": 1})).unwrap();
        let v: serde_json::Value = read_json(&p).unwrap();
        assert_eq!(v["k"], 1);
        assert!(matches!(
            read_json::<serde_json::Value>(&dir.path().join("missing.json")),
            Err(Error::NotFound(_))
        ));
    }

    #[test]
    fn atomic_write_fails_without_parent() {
        let dir = tempfile::tempdir().unwrap();
        let err = write_atomic(&dir.path().join("nope/a.txt"), b"x").unwrap_err();
        assert_eq!(err.code(), "io");
    }

    #[test]
    fn create_dir_durable_creates_missing_ancestors_once() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("a/b/c");
        assert!(create_dir_durable(&deep).unwrap());
        assert!(deep.is_dir());
        assert!(!create_dir_durable(&deep).unwrap());
        sync_dir(dir.path()).unwrap();
    }

    #[test]
    fn temp_names_parse_only_in_the_exact_form_written() {
        assert_eq!(
            atomic_temp_target(".meeting.json.tmp-123-0a1b2c3d"),
            Some(("meeting.json", 123))
        );
        assert_eq!(
            atomic_temp_target(".a.tmp-b.tmp-7-ffffffff"),
            Some(("a.tmp-b", 7))
        );
        for other in [
            "meeting.json",
            "meeting.json.tmp-1-0a1b2c3d",
            "..tmp-1-0a1b2c3d",
            ".x.tmp--0a1b2c3d",
            ".x.tmp-1-0A1B2C3D",
            ".x.tmp-1-0a1b2c3",
            ".x.tmp-1-0a1b2c3d4",
            ".x.tmp-1x-0a1b2c3d",
            ".x.tmp-99999999999-0a1b2c3d",
            ".x.tmp-1",
        ] {
            assert_eq!(atomic_temp_target(other), None, "{other}");
        }
    }

    #[test]
    fn sweep_removes_only_old_temps_of_dead_writers() {
        let dir = tempfile::tempdir().unwrap();
        let probe = Probe {
            me: 10,
            alive: vec![20],
        };
        let files = [
            ".a.json.tmp-30-0000000a",  // dead writer: removed
            ".b.json.tmp-20-0000000b",  // live writer (or a reused PID): kept
            ".c.json.tmp-10-0000000c",  // this process: kept
            "d.json",                   // not a temp
            ".e.json.tmp-30-0000000",   // not the exact form
            ".f.json.tmp-30-0000000f1", // not the exact form
        ];
        for f in files {
            fs::write(dir.path().join(f), b"x").unwrap();
        }
        fs::create_dir(dir.path().join(".g.json.tmp-30-0000000a")).unwrap();
        // Recent files are never removed: another machine may be writing.
        assert_eq!(
            sweep_orphan_temps(dir.path(), &probe, Duration::from_secs(3600)).unwrap(),
            0
        );
        assert_eq!(
            sweep_orphan_temps(dir.path(), &probe, Duration::ZERO).unwrap(),
            1
        );
        assert!(!dir.path().join(files[0]).exists());
        for kept in &files[1..] {
            assert!(dir.path().join(kept).exists(), "{kept}");
        }
        assert!(dir.path().join(".g.json.tmp-30-0000000a").is_dir());
        assert_eq!(
            sweep_orphan_temps(&dir.path().join("missing"), &probe, Duration::ZERO).unwrap(),
            0
        );
    }

    #[test]
    fn write_atomic_tracked_marks_published_before_directory_sync_error() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("manifest.json");
        fs::write(&target, b"old").unwrap();
        fail_next_dir_sync_for(Some("manifest.json"));
        let mut published = false;
        let err = write_atomic_tracked(&target, b"new", &mut published).unwrap_err();
        assert!(
            published,
            "rename already succeeded before dir sync failed: {err}"
        );
        assert_eq!(fs::read(&target).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn anonymous_private_file_is_unlinked_and_rejects_unlink_failure() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let dir = tempfile::tempdir().unwrap();
        let mut file = create_anonymous_private_file(dir.path()).unwrap();
        file.write_all(b"private pcm").unwrap();
        let meta = file.metadata().unwrap();
        assert_eq!(meta.nlink(), 0);
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        // Zero visible entries remain in `dir` even while the handle is open.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        drop(file);

        // Injected unlink failure aborts before any bytes are written, leaving
        // at most a zero-byte placeholder (no sensitive bytes).
        let fail_dir = tempfile::tempdir().unwrap();
        let err = create_anonymous_private_file_unix(fail_dir.path(), |_| {
            Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "injected unlink failure",
            ))
        })
        .unwrap_err();
        assert_eq!(err.code(), "io");
        for entry in fs::read_dir(fail_dir.path()).unwrap() {
            assert_eq!(entry.unwrap().metadata().unwrap().len(), 0);
        }

        // Silent no-op unlink (simulating a filesystem/wrapper ignoring unlink
        // errors) is caught by the `nlink() == 0` guard and cleaned up.
        let noop_dir = tempfile::tempdir().unwrap();
        let err = create_anonymous_private_file_unix(noop_dir.path(), |_| Ok(())).unwrap_err();
        assert_eq!(err.code(), "io");
        assert_eq!(fs::read_dir(noop_dir.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn note_published_output_restores_observer_after_read_error() {
        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("bad.bin");
        let good = dir.path().join("good.bin");
        fs::write(&bad, b"unreadable-handle").unwrap();
        fs::write(&good, b"valid-published-bytes").unwrap();

        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_obs = std::sync::Arc::clone(&seen);
        let _guard = observe_published_output(move |path, _id, mark| {
            seen_obs
                .lock()
                .unwrap()
                .push((path.to_path_buf(), mark.is_full_file()));
            Ok(())
        });

        // Write-only handle causes `full_handle_mark` to fail reading before the
        // observer runs; the TLS observer must still be restored for subsequent calls.
        let mut write_only = fs::OpenOptions::new().write(true).open(&bad).unwrap();
        assert!(note_published_output(&bad, &mut write_only).is_err());

        let mut readable = File::open(&good).unwrap();
        note_published_output(&good, &mut readable).unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![(good, true)]);
    }
}
