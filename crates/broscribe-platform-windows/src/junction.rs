//! Directory links for agent skill folders: NTFS junctions (mount-point
//! reparse points), which, unlike symlinks, need no privilege or Developer
//! Mode. Removing one removes only the reparse point (`RemoveDirectoryW`),
//! never its target's contents.

use std::os::windows::{ffi::OsStrExt as _, fs::OpenOptionsExt as _, io::AsRawHandle as _};
use std::path::{Path, PathBuf};

use broscribe_platform::links::{inspect_entry, not_a_link};
use broscribe_platform::{DirEntryKind, DirLink, Error, Result, plain_verbatim};
use windows::Win32::Foundation::{GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{FSCTL_GET_REPARSE_POINT, FSCTL_SET_REPARSE_POINT};

/// `IO_REPARSE_TAG_MOUNT_POINT` (winnt.h).
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
/// `MAXIMUM_REPARSE_DATA_BUFFER_SIZE` (winnt.h).
const MAX_BUFFER: usize = 16 * 1024;
/// Bytes before `path_buffer`: the reparse header (8) and the mount-point
/// offsets (8).
const HEADER: usize = 16;
/// The NT namespace prefix of a junction's substitute name.
const NT_PREFIX: &str = r"\??\";

/// `REPARSE_DATA_BUFFER` with its `MountPointReparseBuffer` arm, sized for
/// the largest reparse point.
#[repr(C)]
struct MountPointBuffer {
    reparse_tag: u32,
    reparse_data_length: u16,
    reserved: u16,
    substitute_name_offset: u16,
    substitute_name_length: u16,
    print_name_offset: u16,
    print_name_length: u16,
    path_buffer: [u16; (MAX_BUFFER - HEADER) / 2],
}

impl MountPointBuffer {
    fn zeroed() -> Box<Self> {
        Box::new(Self {
            reparse_tag: 0,
            reparse_data_length: 0,
            reserved: 0,
            substitute_name_offset: 0,
            substitute_name_length: 0,
            print_name_offset: 0,
            print_name_length: 0,
            path_buffer: [0; (MAX_BUFFER - HEADER) / 2],
        })
    }
}

fn open_reparse(path: &Path, access: u32) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .access_mode(access)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)
}

fn win_error(path: &Path, error: windows::core::Error) -> Error {
    Error::io_at(
        path,
        std::io::Error::from_raw_os_error(error.code().0 & 0xFFFF),
    )
}

/// The target of the junction at `path`; `None` for another reparse point.
fn junction_target(path: &Path) -> Result<Option<PathBuf>> {
    let file = open_reparse(path, 0).map_err(|e| Error::io_at(path, e))?;
    let mut buffer = MountPointBuffer::zeroed();
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            FSCTL_GET_REPARSE_POINT,
            None,
            0,
            Some((&mut *buffer as *mut MountPointBuffer).cast()),
            MAX_BUFFER as u32,
            Some(&mut returned),
            None,
        )
    }
    .map_err(|e| win_error(path, e))?;
    if buffer.reparse_tag != IO_REPARSE_TAG_MOUNT_POINT {
        return Ok(None);
    }
    let start = usize::from(buffer.substitute_name_offset) / 2;
    let end = start + usize::from(buffer.substitute_name_length) / 2;
    let name = buffer
        .path_buffer
        .get(start..end)
        .ok_or_else(|| Error::Internal(format!("malformed junction at {}", path.display())))?;
    let name = String::from_utf16_lossy(name);
    let name = name.strip_prefix(NT_PREFIX).unwrap_or(&name);
    Ok(Some(plain_verbatim(Path::new(name))))
}

/// NTFS junctions.
pub struct WinDirLink;

impl DirLink for WinDirLink {
    fn inspect(&self, path: &Path) -> Result<DirEntryKind> {
        match inspect_entry(path)? {
            DirEntryKind::Link { target } => Ok(DirEntryKind::Link {
                target: junction_target(path)?.unwrap_or(target),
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
        let print: Vec<u16> = plain_verbatim(target).as_os_str().encode_wide().collect();
        let mut substitute: Vec<u16> = NT_PREFIX.encode_utf16().collect();
        substitute.extend_from_slice(&print);
        // Both names, each NUL-terminated.
        let names = (substitute.len() + 1 + print.len() + 1) * 2;
        if HEADER + names > MAX_BUFFER {
            return Err(Error::InvalidInput(format!(
                "{} is too long for a junction",
                target.display()
            )));
        }
        let mut buffer = MountPointBuffer::zeroed();
        buffer.reparse_tag = IO_REPARSE_TAG_MOUNT_POINT;
        buffer.reparse_data_length = (8 + names) as u16;
        buffer.substitute_name_offset = 0;
        buffer.substitute_name_length = (substitute.len() * 2) as u16;
        buffer.print_name_offset = ((substitute.len() + 1) * 2) as u16;
        buffer.print_name_length = (print.len() * 2) as u16;
        buffer.path_buffer[..substitute.len()].copy_from_slice(&substitute);
        let at = substitute.len() + 1;
        buffer.path_buffer[at..at + print.len()].copy_from_slice(&print);

        // A junction is an empty folder carrying the reparse point; `create_dir`
        // refuses an existing entry, so nothing is ever replaced.
        std::fs::create_dir(link).map_err(|e| Error::io_at(link, e))?;
        let set = open_reparse(link, GENERIC_WRITE.0)
            .map_err(|e| Error::io_at(link, e))
            .and_then(|file| {
                unsafe {
                    DeviceIoControl(
                        HANDLE(file.as_raw_handle()),
                        FSCTL_SET_REPARSE_POINT,
                        Some((&*buffer as *const MountPointBuffer).cast()),
                        (HEADER + names) as u32,
                        None,
                        0,
                        None,
                        None,
                    )
                }
                .map_err(|e| win_error(link, e))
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
