//! A directory opened one component at a time, never through a link.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Seek as _};
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use unix as native;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as native;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Kind {
    File,
    Folder,
    Link,
    #[cfg(unix)]
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Stamp {
    pub kind: Kind,
    id: (u64, u128),
    pub(super) len: u64,
    times: (i64, i64, i64, i64),
}

/// Physical identity of an opened file, preserved by a hard link.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FileIdentity(u64, [u8; 16]);

impl FileIdentity {
    pub fn from_journal(value: &str) -> Option<Self> {
        let (volume, number) = value.split_once('-')?;
        Some(Self(
            u64::from_str_radix(volume, 16).ok()?,
            u128::from_str_radix(number, 16).ok()?.to_le_bytes(),
        ))
    }

    pub fn to_journal(self) -> String {
        format!("{:x}-{:x}", self.0, u128::from_le_bytes(self.1))
    }

    pub fn from_file(file: &File) -> io::Result<Self> {
        native::stamp(file).map(Stamp::identity)
    }

    /// Only a regular file with one name may be modified in place on restart.
    pub fn from_single_link(file: &File) -> io::Result<Option<Self>> {
        let (stamp, links) = native::stamp_with_links(file)?;
        Ok((stamp.kind == Kind::File && links == 1).then(|| stamp.identity()))
    }

    pub fn from_dir(path: &Path) -> io::Result<Self> {
        let target;
        let path = match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => {
                target = parent.join(name);
                target.as_path()
            }
            _ => path,
        };
        native::root(path)
            .and_then(|dir| native::stamp(&dir))
            .map(Stamp::identity)
    }

    /// Whether this live file matches an identity persisted across restarts or
    /// reboots, anchored to its containing BroScribe folder.
    pub fn matches_persisted(self, persisted: Self, container: Self) -> bool {
        // Unix `st_dev` can shift across APFS/Linux remounts; matching `st_ino`
        // on the owning folder's live volume still rejects copies, other files,
        // and cross-mount bind mounts while keeping exact matches valid.
        self == persisted || (cfg!(unix) && self.1 == persisted.1 && self.0 == container.0)
    }
}

/// Identity, length and modification and change times of an opened file.
/// Any write through any name changes it (the change time cannot be set
/// back), so a full read bracketed by two equal versions saw one content.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileVersion(Stamp);

impl FileVersion {
    pub fn from_file(file: &File) -> io::Result<Self> {
        native::stamp(file).map(Self)
    }

    pub(crate) fn identity(self) -> FileIdentity {
        self.0.identity()
    }

    pub(super) fn from_stamp(stamp: Stamp) -> Self {
        Self(stamp)
    }
}

impl Stamp {
    pub(super) fn identity(self) -> FileIdentity {
        FileIdentity(self.id.0, self.id.1.to_le_bytes())
    }

    pub(super) fn len(self) -> u64 {
        self.len
    }
}

pub(super) struct Dir(File, bool);

/// Keep scratch-file mutations relative to one directory handle, even across
/// long network waits. Pin its parent too, so relocating the same scratch
/// directory into a replacement staging tree cannot redirect writes.
pub struct PinnedDirectory(Dir, PathBuf, FileIdentity);

impl PinnedDirectory {
    pub fn open(path: &Path) -> io::Result<Self> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let dir = Dir(native::root(parent)?, false);
        Ok(Self(
            dir.child(name)?,
            path.to_owned(),
            dir.stamp()?.identity(),
        ))
    }

    pub fn check(&self) -> io::Result<FileIdentity> {
        let id = self.0.stamp()?.identity();
        if FileIdentity::from_dir(self.1.parent().unwrap())? != self.2
            || FileIdentity::from_dir(&self.1)? != id
        {
            return Err(io::Error::other("scratch directory changed"));
        }
        Ok(id)
    }

    /// Inspect a relative file without traversing links. Removing a name
    /// only frees space if it is the file's sole link.
    pub fn single_link_file(&self, relative: &Path) -> Option<(FileIdentity, u64)> {
        let mut dir = &self.0;
        let mut child;
        for component in relative.parent()?.components() {
            let Component::Normal(name) = component else {
                return None;
            };
            child = dir.child(name).ok()?;
            dir = &child;
        }
        let (stamp, links) = dir.entry_with_links(relative.file_name()?).ok()?;
        (stamp.kind == Kind::File && links == 1).then(|| (stamp.identity(), stamp.len()))
    }

    fn leaf<'a>(&self, path: &'a Path) -> io::Result<&'a OsStr> {
        if path.parent() != Some(&self.1) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        path.file_name().ok_or(io::ErrorKind::InvalidInput.into())
    }

    pub fn create(&self, path: &Path) -> io::Result<File> {
        self.check()?;
        self.0.create_file(self.leaf(path)?)
    }

    pub fn remove(&self, path: &Path) -> io::Result<()> {
        self.check()?;
        let name = self.leaf(path)?;
        match self.0.entry(name) {
            Ok(stamp) if stamp.kind == Kind::File => self.0.unlink(name, stamp),
            Ok(_) => Err(io::ErrorKind::InvalidInput.into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub fn replace(&self, file: &File, from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (self.leaf(from)?, self.leaf(to)?);
        let mut delays = [10, 25, 50, 100].into_iter();
        loop {
            self.check()?;
            match self.0.replace_file(file, from, to) {
                Err(e)
                    if cfg!(windows)
                        && matches!(e.raw_os_error(), Some(5 | 32))
                        && let Some(ms) = delays.next() =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(ms))
                }
                result => return result.and_then(|()| self.0.sync()),
            }
        }
    }
}

pub(super) fn persist_noclobber(
    scratch: tempfile::NamedTempFile,
    target: &Path,
) -> Result<File, tempfile::PersistError> {
    #[cfg(unix)]
    return scratch.persist_noclobber(target);

    #[cfg(windows)]
    match windows::rename_noclobber(scratch.path(), target) {
        Ok(()) => Ok(scratch.into_file()),
        Err(error) => Err(tempfile::PersistError {
            error,
            file: scratch,
        }),
    }
}

impl Dir {
    pub fn open(path: &Path) -> io::Result<Self> {
        Self::open_with(path, false)
    }

    /// Opens an export destination one component at a time without following
    /// symlinks or junctions, while permitting Windows non-name-surrogate
    /// directory reparse points (such as OneDrive cloud folders).
    pub fn open_export(path: &Path) -> io::Result<Self> {
        Self::open_with(path, true)
    }

    /// Re-opens `path` using the same directory-reparse policy as `self`.
    pub fn reopen(&self, path: &Path) -> io::Result<Self> {
        Self::open_with(path, self.1)
    }

    fn open_with(path: &Path, allow_non_surrogate_dir: bool) -> io::Result<Self> {
        let mut components = path.components().peekable();
        let mut root = PathBuf::new();
        if let Some(Component::Prefix(prefix)) = components.peek() {
            root.push(prefix.as_os_str());
            components.next();
        }
        let Some(Component::RootDir) = components.next() else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        root.push(Component::RootDir.as_os_str());
        let mut dir = Self(
            native::root_with(&root, allow_non_surrogate_dir)?,
            allow_non_surrogate_dir,
        );
        for component in components {
            let Component::Normal(name) = component else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            dir = dir.child(name)?;
        }
        Ok(dir)
    }

    pub fn child(&self, name: &OsStr) -> io::Result<Self> {
        native::child_with(&self.0, name, self.1).map(|file| Self(file, self.1))
    }

    pub fn create_child(&self, name: &OsStr) -> io::Result<Self> {
        native::create_child(&self.0, name).map(|file| Self(file, self.1))
    }

    pub fn create_file(&self, name: &OsStr) -> io::Result<File> {
        native::create_file(&self.0, name)
    }

    pub fn sync_existing_file(&self, name: &OsStr, expected: Stamp) -> io::Result<()> {
        let file = native::open_for_sync(&self.0, name)?;
        let (stamp, links) = native::stamp_with_links(&file)?;
        verify(stamp, expected)?;
        if links != 1 || stamp.kind != Kind::File {
            return Err(io::Error::other("expected a single regular file"));
        }
        crate::fsutil::sync_file(&file)
    }

    /// Copy an already-written file into a fresh name on filesystems without exclusive rename or links.
    pub fn copy_exclusive(&self, name: &OsStr, source: &mut File) -> io::Result<FileIdentity> {
        let mut destination_may_exist = false;
        self.copy_exclusive_tracked(name, source, &mut destination_may_exist)
    }

    /// [`Self::copy_exclusive`] that sets `*destination_may_exist = true` once
    /// the destination is created and clears it only if rollback proves the
    /// destination was unlinked.
    pub fn copy_exclusive_tracked(
        &self,
        name: &OsStr,
        source: &mut File,
        destination_may_exist: &mut bool,
    ) -> io::Result<FileIdentity> {
        let source_stamp = native::stamp(source)?;
        let modified = source.metadata()?.modified()?;
        source.rewind()?;
        let mut dest = self.create_file(name)?;
        *destination_may_exist = true;
        #[cfg(test)]
        let mut skip_rollback = false;
        #[cfg(not(test))]
        let skip_rollback = false;
        let result = (|| {
            io::copy(source, &mut dest)?;
            verify(native::stamp(source)?, source_stamp)?;
            dest.set_modified(modified)?;
            crate::fsutil::sync_file(&dest)?;
            #[cfg(test)]
            if let Some(fail_rollback) = take_copy_failpoint() {
                skip_rollback = fail_rollback;
                return Err(io::Error::other("injected post-copy failure"));
            }
            let stamp = native::stamp(&dest)?;
            verify(self.entry(name)?, stamp)?;
            Ok(stamp.identity())
        })();
        if result.is_err() && !skip_rollback {
            let rolled_back = match native::stamp(&dest) {
                Ok(stamp) => match self.unlink(name, stamp) {
                    Ok(()) => true,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => true,
                    Err(_) => false,
                },
                Err(_) => false,
            };
            if rolled_back {
                *destination_may_exist = false;
            }
        }
        result
    }

    pub fn sync(&self) -> io::Result<()> {
        #[cfg(unix)]
        native::sync(&self.0)?;
        Ok(())
    }

    pub fn stamp(&self) -> io::Result<Stamp> {
        native::dir_stamp(&self.0, self.1)
    }

    pub fn entry(&self, name: &OsStr) -> io::Result<Stamp> {
        native::entry(&self.0, name)
    }

    pub fn entry_with_links(&self, name: &OsStr) -> io::Result<(Stamp, u64)> {
        native::entry_with_links(&self.0, name)
    }

    pub fn read_file(&self, name: &OsStr) -> io::Result<(File, Stamp)> {
        let file = native::read(&self.0, name)?;
        let stamp = native::stamp(&file)?;
        Ok((file, stamp))
    }

    pub fn read_file_with_links(&self, name: &OsStr) -> io::Result<(File, Stamp, u64)> {
        let file = native::read(&self.0, name)?;
        let (stamp, links) = native::stamp_with_links(&file)?;
        Ok((file, stamp, links))
    }

    pub fn unlink(&self, name: &OsStr, expected: Stamp) -> io::Result<()> {
        native::unlink(&self.0, name, expected)
    }

    pub fn replace_file(&self, scratch: &File, from: &OsStr, to: &OsStr) -> io::Result<()> {
        native::replace_file(&self.0, scratch, from, to)
    }
}

/// The volume and file number of an open file.
pub(super) fn identity(file: &File) -> io::Result<(u64, u128)> {
    native::stamp(file).map(|stamp| stamp.id)
}

pub(super) fn verify(current: Stamp, expected: Stamp) -> io::Result<()> {
    if current.kind == expected.kind
        && (current == expected || (current.kind == Kind::Folder && current.id == expected.id))
    {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "changed since planning",
        ))
    }
}

#[cfg(test)]
thread_local! {
    /// Test hook for `copy_exclusive_tracked`: `Some(true)` injects a post-copy
    /// error whose rollback unlink also fails; `Some(false)` injects a post-copy
    /// error with a normal rollback unlink.
    static COPY_FAILPOINT: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_copy_failpoint(fail_rollback: Option<bool>) {
    COPY_FAILPOINT.set(fail_rollback);
}

#[cfg(test)]
fn take_copy_failpoint() -> Option<bool> {
    COPY_FAILPOINT.take()
}

#[cfg(unix)]
mod unix {
    use super::*;
    use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, Stat};

    const OPEN: OFlags = OFlags::RDONLY
        .union(OFlags::CLOEXEC)
        .union(OFlags::NOFOLLOW);

    #[cfg(target_vendor = "apple")]
    const SEARCH: OFlags = OFlags::from_bits_retain(libc::O_SEARCH as _);
    #[cfg(not(target_vendor = "apple"))]
    const SEARCH: OFlags = OFlags::PATH;

    const WALK: OFlags = SEARCH
        .union(OFlags::CLOEXEC)
        .union(OFlags::NOFOLLOW)
        .union(OFlags::DIRECTORY);

    pub(super) fn root(path: &Path) -> io::Result<File> {
        Ok(fs::open(path, WALK, Mode::empty())?.into())
    }

    pub(super) fn root_with(path: &Path, _allow_non_surrogate_dir: bool) -> io::Result<File> {
        root(path)
    }

    pub(super) fn child(dir: &File, name: &OsStr) -> io::Result<File> {
        Ok(fs::openat(dir, name, WALK, Mode::empty())?.into())
    }

    pub(super) fn child_with(
        dir: &File,
        name: &OsStr,
        _allow_non_surrogate_dir: bool,
    ) -> io::Result<File> {
        child(dir, name)
    }

    pub(super) fn create_child(dir: &File, name: &OsStr) -> io::Result<File> {
        fs::mkdirat(dir, name, Mode::RWXU)?;
        child(dir, name)
    }

    pub(super) fn create_file(dir: &File, name: &OsStr) -> io::Result<File> {
        let flags =
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::CREATE | OFlags::EXCL;
        Ok(fs::openat(dir, name, flags, Mode::RUSR | Mode::WUSR)?.into())
    }

    pub(super) fn sync(dir: &File) -> io::Result<()> {
        #[cfg(any(test, all(debug_assertions, feature = "test-no-fsync")))]
        {
            let _ = dir;
            Ok(())
        }
        #[cfg(not(any(test, all(debug_assertions, feature = "test-no-fsync"))))]
        {
            // The walking handle can be search-only. Open the same directory for fsync.
            let file =
                fs::openat(dir, ".", OPEN | OFlags::DIRECTORY, Mode::empty()).map(File::from);
            file.map_err(io::Error::from)
                .and_then(|file| file.sync_all())
                .or_else(|error| {
                    use io::ErrorKind::*;
                    if matches!(error.kind(), InvalidInput | Unsupported | PermissionDenied) {
                        Ok(())
                    } else {
                        Err(error)
                    }
                })
        }
    }

    pub(super) fn read(dir: &File, name: &OsStr) -> io::Result<File> {
        Ok(fs::openat(dir, name, OPEN | OFlags::NONBLOCK, Mode::empty())?.into())
    }

    pub(super) fn open_for_sync(dir: &File, name: &OsStr) -> io::Result<File> {
        let flags = OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        Ok(fs::openat(dir, name, flags, Mode::empty())?.into())
    }

    pub(super) fn stamp(file: &File) -> io::Result<Stamp> {
        Ok(from_stat(fs::fstat(file)?))
    }

    #[allow(clippy::unnecessary_cast)]
    pub(super) fn stamp_with_links(file: &File) -> io::Result<(Stamp, u64)> {
        let stat = fs::fstat(file)?;
        Ok((from_stat(stat), stat.st_nlink as u64))
    }

    pub(super) fn dir_stamp(file: &File, _allow_non_surrogate_dir: bool) -> io::Result<Stamp> {
        stamp(file)
    }

    pub(super) fn entry(dir: &File, name: &OsStr) -> io::Result<Stamp> {
        Ok(from_stat(fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?))
    }

    #[allow(clippy::unnecessary_cast)]
    pub(super) fn entry_with_links(dir: &File, name: &OsStr) -> io::Result<(Stamp, u64)> {
        let stat = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        Ok((from_stat(stat), stat.st_nlink as u64))
    }

    pub(super) fn unlink(dir: &File, name: &OsStr, expected: Stamp) -> io::Result<()> {
        verify(entry(dir, name)?, expected)?;
        #[cfg(test)]
        super::super::before_unlink();
        let flags = if expected.kind == Kind::Folder {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        Ok(fs::unlinkat(dir, name, flags)?)
    }

    pub(super) fn replace_file(
        dir: &File,
        _scratch: &File,
        from: &OsStr,
        to: &OsStr,
    ) -> io::Result<()> {
        Ok(fs::renameat(dir, from, dir, to)?)
    }

    // Stat field widths differ between Unix ABIs.
    #[allow(clippy::unnecessary_cast)]
    fn from_stat(stat: Stat) -> Stamp {
        let kind = match FileType::from_raw_mode(stat.st_mode as _) {
            FileType::RegularFile => Kind::File,
            FileType::Directory => Kind::Folder,
            FileType::Symlink => Kind::Link,
            _ => Kind::Other,
        };
        Stamp {
            kind,
            id: (stat.st_dev as u64, stat.st_ino as u128),
            len: stat.st_size as u64,
            times: (
                stat.st_mtime as i64,
                stat.st_mtime_nsec as i64,
                stat.st_ctime as i64,
                stat.st_ctime_nsec as i64,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn file_identity_matches_persisted_across_shifted_unix_st_dev() {
        let persisted = FileIdentity(0x100_0011, 42u128.to_le_bytes());
        let actual = FileIdentity(0x100_0010, 42u128.to_le_bytes());
        let container = FileIdentity(0x100_0010, 99u128.to_le_bytes());
        assert_ne!(actual, persisted, "strict equality keeps checking st_dev");
        assert!(actual.matches_persisted(persisted, container));

        let other_ino = FileIdentity(0x100_0010, 43u128.to_le_bytes());
        assert!(!other_ino.matches_persisted(persisted, container));

        // Exact match stays valid even if the containing folder reports another st_dev
        // (e.g. overlayfs without xino, or .queue mounted on a separate volume).
        let other_mount = FileIdentity(0x100_0012, 99u128.to_le_bytes());
        assert!(persisted.matches_persisted(persisted, other_mount));
        // Shifted st_dev still requires matching the containing folder's live st_dev
        // (rejecting a cross-mount bind mount with the same st_ino).
        assert!(!actual.matches_persisted(persisted, other_mount));
    }

    #[cfg(windows)]
    #[test]
    fn file_identity_matches_persisted_requires_same_windows_volume_serial() {
        let persisted = FileIdentity(0x1234_5678, 42u128.to_le_bytes());
        let container = FileIdentity(0x1234_5678, 99u128.to_le_bytes());
        assert!(persisted.matches_persisted(persisted, container));

        let shifted_volume = FileIdentity(0x1234_5678 ^ 1, 42u128.to_le_bytes());
        let shifted_container = FileIdentity(0x1234_5678 ^ 1, 99u128.to_le_bytes());
        assert!(!shifted_volume.matches_persisted(persisted, shifted_container));

        let other_id = FileIdentity(0x1234_5678, 43u128.to_le_bytes());
        assert!(!other_id.matches_persisted(persisted, container));
    }

    #[test]
    fn file_identity_from_dir_accepts_folders_and_rejects_files_and_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("folder");
        std::fs::create_dir(&dir).unwrap();
        let file_path = dir.join("chunk.f32");
        std::fs::write(&file_path, b"audio").unwrap();

        let dir_id = FileIdentity::from_dir(&dir).unwrap();
        let file_id = FileIdentity::from_file(&File::open(&file_path).unwrap()).unwrap();
        assert_eq!(dir_id.0, file_id.0);
        assert!(FileIdentity::from_dir(&file_path).is_err());

        #[cfg(unix)]
        {
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(&dir, &link).unwrap();
            assert!(FileIdentity::from_dir(&link).is_err());
            let with_slash = PathBuf::from(format!("{}/", link.display()));
            assert!(FileIdentity::from_dir(&with_slash).is_err());
        }
    }
}
