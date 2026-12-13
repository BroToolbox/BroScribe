//! Links for agent access (design §11): directory links for agent skill
//! folders (a symlink on Unix, an NTFS junction on Windows; fake:
//! [`crate::fakes::FakeDirLink`]) and the Unix-only `~/.local/bin` CLI link
//! and file modes. Removing a link never follows or touches its target.

use std::path::{Path, PathBuf};

use crate::{Error, Result};

/// What is at a path, read without following a link there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirEntryKind {
    Missing,
    /// A real directory (not a link).
    Directory,
    /// A symlink or junction, with its target as recorded (possibly relative
    /// to the link's folder, possibly dangling).
    Link {
        target: PathBuf,
    },
    /// A file or anything else.
    Other,
}

/// Directory links for skill folders.
pub trait DirLink: Send + Sync {
    /// What is at `path`, without following a link there.
    fn inspect(&self, path: &Path) -> Result<DirEntryKind>;
    /// Creates `link` pointing at the directory `target` (absolute). `link`
    /// must not exist; its parent must.
    fn create_dir_link(&self, link: &Path, target: &Path) -> Result<()>;
    /// Removes the link at `link` itself, never its target; refuses
    /// anything that is not a link.
    fn remove_dir_link(&self, link: &Path) -> Result<()>;
}

/// [`DirLink::inspect`] through `std::fs` (symlinks; on Windows also
/// junctions, which `std` reports as symlinks).
pub fn inspect_entry(path: &Path) -> Result<DirEntryKind> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(DirEntryKind::Missing),
        Err(e) => return Err(Error::io_at(path, e)),
    };
    Ok(if meta.file_type().is_symlink() {
        DirEntryKind::Link {
            target: std::fs::read_link(path).map_err(|e| Error::io_at(path, e))?,
        }
    } else if meta.is_dir() {
        DirEntryKind::Directory
    } else {
        DirEntryKind::Other
    })
}

/// The error of [`DirLink::remove_dir_link`] on something that is not a link.
pub fn not_a_link(path: &Path) -> Error {
    Error::InvalidInput(format!("{} is not a link; left alone", path.display()))
}

/// Unix directory links: symlinks.
#[cfg(unix)]
pub struct UnixDirLink;

#[cfg(unix)]
impl DirLink for UnixDirLink {
    fn inspect(&self, path: &Path) -> Result<DirEntryKind> {
        inspect_entry(path)
    }

    fn create_dir_link(&self, link: &Path, target: &Path) -> Result<()> {
        std::os::unix::fs::symlink(target, link).map_err(|e| Error::io_at(link, e))
    }

    fn remove_dir_link(&self, link: &Path) -> Result<()> {
        match inspect_entry(link)? {
            // Unlinks the symlink itself; its target is never opened.
            DirEntryKind::Link { .. } => {
                std::fs::remove_file(link).map_err(|e| Error::io_at(link, e))
            }
            _ => Err(not_a_link(link)),
        }
    }
}

/// Whether this system has the `~/.local/bin` CLI link (Unix only).
pub const FILE_LINKS: bool = cfg!(unix);

/// Creates the file symlink `link` to `target`; `Unsupported` off Unix.
pub fn symlink_file(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(not(unix))]
    {
        let _ = (target, link);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "linking the CLI needs a Unix system",
        ))
    }
}

/// Sets Unix permission bits; does nothing elsewhere.
pub fn set_unix_mode(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| Error::io_at(path, e))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

/// The Unix permission bits of `path` (links followed); `None` elsewhere or
/// when it cannot be read.
pub fn unix_mode(path: &Path) -> Option<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn unix_links_are_inspected_and_removed_without_their_target() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("SKILL.md"), b"keep").unwrap();
        let link = tmp.path().join("link");
        let links = UnixDirLink;
        assert_eq!(links.inspect(&link).unwrap(), DirEntryKind::Missing);
        links.create_dir_link(&link, &target).unwrap();
        assert_eq!(
            links.inspect(&link).unwrap(),
            DirEntryKind::Link {
                target: target.clone()
            }
        );
        assert_eq!(links.inspect(&target).unwrap(), DirEntryKind::Directory);
        assert_eq!(
            links.inspect(&target.join("SKILL.md")).unwrap(),
            DirEntryKind::Other
        );
        assert!(links.create_dir_link(&link, &target).is_err());
        assert!(links.remove_dir_link(&target).is_err());
        links.remove_dir_link(&link).unwrap();
        assert_eq!(links.inspect(&link).unwrap(), DirEntryKind::Missing);
        assert_eq!(std::fs::read(target.join("SKILL.md")).unwrap(), b"keep");
    }
}
