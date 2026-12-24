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
    len: u64,
    times: (i64, i64, i64, i64),
}

/// Physical identity of an opened file, preserved by a hard link.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FileIdentity(u64, [u8; 16]);

impl FileIdentity {
    pub fn from_journal(value: &str) -> Option<Self> {
        let (volume, number) = value.split_once('-')?;
        Some(Self(
            u64::from_str_radix(volume, 16).ok()?,
            u128::from_str_radix(number, 16).ok()?.to_le_bytes(),
        ))
    }

    pub fn from_file(file: &File) -> io::Result<Self> {
        native::stamp(file).map(Stamp::identity)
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

    pub(super) fn from_stamp(stamp: Stamp) -> Self {
        Self(stamp)
    }
}

impl Stamp {
    pub(super) fn identity(self) -> FileIdentity {
        FileIdentity(self.id.0, self.id.1.to_le_bytes())
    }
}

pub(super) struct Dir(File);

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
        let mut dir = Self(native::root(&root)?);
        for component in components {
            let Component::Normal(name) = component else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            dir = dir.child(name)?;
        }
        Ok(dir)
    }

    pub fn child(&self, name: &OsStr) -> io::Result<Self> {
        native::child(&self.0, name).map(Self)
    }

    pub fn create_child(&self, name: &OsStr) -> io::Result<Self> {
        native::create_child(&self.0, name).map(Self)
    }

    pub fn create_file(&self, name: &OsStr) -> io::Result<File> {
        native::create_file(&self.0, name)
    }

    /// Copy an already-written file into a fresh name on filesystems without exclusive rename or links.
    pub fn copy_exclusive(&self, name: &OsStr, source: &mut File) -> io::Result<FileIdentity> {
        let source_stamp = native::stamp(source)?;
        let modified = source.metadata()?.modified()?;
        source.rewind()?;
        let mut dest = self.create_file(name)?;
        let result = (|| {
            io::copy(source, &mut dest)?;
            verify(native::stamp(source)?, source_stamp)?;
            dest.set_modified(modified)?;
            crate::fsutil::sync_file(&dest)?;
            let stamp = native::stamp(&dest)?;
            verify(self.entry(name)?, stamp)?;
            Ok(stamp.identity())
        })();
        if result.is_err()
            && let Ok(stamp) = native::stamp(&dest)
        {
            let _ = self.unlink(name, stamp);
        }
        result
    }

    pub fn sync(&self) -> io::Result<()> {
        #[cfg(unix)]
        native::sync(&self.0)?;
        Ok(())
    }

    pub fn stamp(&self) -> io::Result<Stamp> {
        native::stamp(&self.0)
    }

    pub fn entry(&self, name: &OsStr) -> io::Result<Stamp> {
        native::entry(&self.0, name)
    }

    pub fn read_file(&self, name: &OsStr) -> io::Result<(File, Stamp)> {
        let file = native::read(&self.0, name)?;
        let stamp = native::stamp(&file)?;
        Ok((file, stamp))
    }

    pub fn unlink(&self, name: &OsStr, expected: Stamp) -> io::Result<()> {
        native::unlink(&self.0, name, expected)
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

    pub(super) fn child(dir: &File, name: &OsStr) -> io::Result<File> {
        Ok(fs::openat(dir, name, WALK, Mode::empty())?.into())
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

    pub(super) fn stamp(file: &File) -> io::Result<Stamp> {
        Ok(from_stat(fs::fstat(file)?))
    }

    pub(super) fn entry(dir: &File, name: &OsStr) -> io::Result<Stamp> {
        Ok(from_stat(fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?))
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
