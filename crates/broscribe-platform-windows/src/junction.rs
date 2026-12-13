//! Directory links for agent skill folders: NTFS junctions (mount-point
//! reparse points), which, unlike symlinks, need no privilege or Developer
//! Mode. Removing one removes only the reparse point (`RemoveDirectoryW`),
//! never its target's contents. Junctions are read through `std::fs`
//! (`read_link` decodes mount points); only creating one needs the ioctl.

use std::os::windows::{ffi::OsStrExt as _, fs::OpenOptionsExt as _, io::AsRawHandle as _};
use std::path::Path;

use broscribe_platform::links::{inspect_entry, not_a_link};
use broscribe_platform::{DirEntryKind, DirLink, Error, Result, plain_verbatim};
use windows::Win32::Foundation::{GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;

use crate::mount_point::{Refused, mount_point_buffer};

/// NTFS junctions.
pub struct WinDirLink;

impl DirLink for WinDirLink {
    fn inspect(&self, path: &Path) -> Result<DirEntryKind> {
        match inspect_entry(path)? {
            // `read_link` answers a junction's `\??\X:\…` as `\\?\X:\…`.
            DirEntryKind::Link { target } => Ok(DirEntryKind::Link {
                target: plain_verbatim(&target),
            }),
            kind => Ok(kind),
        }
    }

    fn create_dir_link(&self, link: &Path, target: &Path) -> Result<()> {
        if !target.is_absolute() {
            return Err(Error::InvalidInput(format!(
                "a junction needs an absolute target, not {}",
                target.display()
            )));
        }
        // Resolves `.` and `..` of a plain path, which the NT name below
        // would take literally; a verbatim path comes back unchanged.
        let full = std::path::absolute(target).map_err(|e| Error::io_at(target, e))?;
        let wide: Vec<u16> = full.as_os_str().encode_wide().collect();
        let buffer = mount_point_buffer(&wide).map_err(|refused| {
            Error::InvalidInput(match refused {
                Refused::NotLocalDrive => format!(
                    "a junction needs a local drive path, not {}",
                    target.display()
                ),
                Refused::TooLong => format!("{} is too long for a junction", target.display()),
            })
        })?;
        let length = u32::try_from(buffer.len())
            .map_err(|_| Error::InvalidInput(format!("{} is too long", target.display())))?;

        // A junction is an empty folder carrying the reparse point; `create_dir`
        // refuses an existing entry, so nothing is ever replaced.
        std::fs::create_dir(link).map_err(|e| Error::io_at(link, e))?;
        let set = std::fs::OpenOptions::new()
            .access_mode(GENERIC_WRITE.0)
            .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
            .open(link)
            .map_err(|e| Error::io_at(link, e))
            .and_then(|file| {
                // A synchronous call needs somewhere to write the byte count.
                let mut returned = 0u32;
                unsafe {
                    DeviceIoControl(
                        HANDLE(file.as_raw_handle()),
                        FSCTL_SET_REPARSE_POINT,
                        Some(buffer.as_ptr().cast()),
                        length,
                        None,
                        0,
                        Some(&mut returned),
                        None,
                    )
                }
                .map_err(|e| {
                    Error::io_at(link, std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
                })
            });
        if set.is_err() {
            // Only the empty folder made above.
            let _ = std::fs::remove_dir(link);
        }
        set
    }

    fn remove_dir_link(&self, link: &Path) -> Result<()> {
        match inspect_entry(link)? {
            // Removes the reparse point and its empty folder; never
            // `remove_dir_all`, which could reach the target.
            DirEntryKind::Link { .. } => std::fs::remove_dir(link)
                .or_else(|_| std::fs::remove_file(link))
                .map_err(|e| Error::io_at(link, e)),
            _ => Err(not_a_link(link)),
        }
    }
}
