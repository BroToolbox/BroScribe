use super::*;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
use std::ptr::{null, null_mut};

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
    FILE_RENAME_INFORMATION, FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS,
    FILE_SYNCHRONOUS_IO_NONALERT, FileRenameInformation, FileRenameInformationEx, NtCreateFile,
    NtSetInformationFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, OBJ_CASE_INSENSITIVE,
    RtlNtStatusToDosError, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// Microsoft reparse-tag bit marking a name surrogate (symlinks, junctions,
/// mount points). Non-surrogate directory reparse points such as OneDrive
/// `IO_REPARSE_TAG_CLOUD_*` do not redirect paths.
const REPARSE_TAG_NAME_SURROGATE: u32 = 0x2000_0000;

fn is_non_surrogate_reparse_tag(tag: u32) -> bool {
    tag != 0 && tag & REPARSE_TAG_NAME_SURROGATE == 0
}

pub(super) fn rename_noclobber(source: &Path, target: &Path) -> io::Result<()> {
    let wide = |path: &Path| -> io::Result<Vec<u16>> {
        let mut path: Vec<u16> = path.as_os_str().encode_wide().collect();
        if path.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        path.push(0);
        Ok(path)
    };
    let source = wide(source)?;
    let target = wide(target)?;
    // The scratch is already an ordinary file. Changing its attributes before
    // a failed rename would invalidate its verified change time on retry.
    if unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Atomically replaces `to` inside the pinned `dir` handle using the verified
/// open `scratch` handle via `NtSetInformationFile` (no Win32 path traversal).
/// Refuses pre-existing directories and reparse-point leaves (such as file
/// symlinks) via a no-follow lookup through `dir`. Prefers POSIX semantics so
/// an open destination file with delete sharing can be replaced, falling back
/// to `FileRenameInformation` on filesystems that do not support
/// `FileRenameInformationEx`.
pub(super) fn replace_file(
    dir: &File,
    scratch: &File,
    _from: &OsStr,
    to: &OsStr,
) -> io::Result<()> {
    let name = valid_leaf_utf16(to)?;
    // Check `to` through the pinned directory without following reparse points:
    // allow absence or an ordinary file, refuse directories and reparse leaves.
    match entry(dir, to) {
        Ok(existing) if existing.kind == Kind::File => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot overwrite a directory or reparse point",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    match replace_file_with_class(dir, scratch, &name, true) {
        Ok(()) => Ok(()),
        Err(error) if unsupported_info(&error) => {
            replace_file_with_class(dir, scratch, &name, false)
        }
        Err(error) => Err(error),
    }
}

fn valid_leaf_utf16(to: &OsStr) -> io::Result<Vec<u16>> {
    let name: Vec<u16> = to.encode_wide().collect();
    if name.is_empty() || name.iter().any(|&c| matches!(c, 0 | 47 | 58 | 92)) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(name)
}

fn replace_file_with_class(
    dir: &File,
    scratch: &File,
    name: &[u16],
    use_ex: bool,
) -> io::Result<()> {
    let name_bytes = u32::try_from(
        name.len()
            .checked_mul(2)
            .ok_or(io::ErrorKind::InvalidInput)?,
    )
    .map_err(|_| io::ErrorKind::InvalidInput)?;
    let header = std::mem::offset_of!(FILE_RENAME_INFORMATION, FileName);
    // Microsoft's `FILE_RENAME_INFORMATION` remarks specify a buffer of at
    // least `size_of::<FILE_RENAME_INFORMATION>() + FileNameLength` bytes so
    // single-code-unit names (e.g. `x`, 2 bytes) never fail with
    // `STATUS_INFO_LENGTH_MISMATCH`.
    let total = size_of::<FILE_RENAME_INFORMATION>()
        .checked_add(name_bytes as usize)
        .ok_or(io::ErrorKind::InvalidInput)?;
    let total_u32 = u32::try_from(total).map_err(|_| io::ErrorKind::InvalidInput)?;
    let align_units = total.div_ceil(size_of::<FILE_RENAME_INFORMATION>());
    let mut storage = vec![FILE_RENAME_INFORMATION::default(); align_units.max(1)];
    // `storage` is aligned for `FILE_RENAME_INFORMATION` and spans at least
    // `total` bytes (`total >= header + name_bytes`). Zeroing all `total` bytes
    // guarantees initialized struct and union padding before writing fields.
    unsafe {
        let base = storage.as_mut_ptr();
        std::ptr::write_bytes(base.cast::<u8>(), 0, total);
        if use_ex {
            (*base).Anonymous.Flags = FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS;
        } else {
            (*base).Anonymous.ReplaceIfExists = true;
        }
        (*base).RootDirectory = dir.as_raw_handle();
        (*base).FileNameLength = name_bytes;
        std::ptr::copy_nonoverlapping(
            name.as_ptr().cast::<u8>(),
            base.cast::<u8>().add(header),
            name_bytes as usize,
        );
    }
    let info_class = if use_ex {
        FileRenameInformationEx
    } else {
        FileRenameInformation
    };
    let mut status = IO_STATUS_BLOCK::default();
    // `storage` stays alive across this synchronous NT call and spans `total_u32` bytes.
    let nt = unsafe {
        NtSetInformationFile(
            scratch.as_raw_handle(),
            &mut status,
            storage.as_ptr().cast(),
            total_u32,
            info_class,
        )
    };
    if nt < 0 {
        Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(nt) } as i32,
        ))
    } else {
        Ok(())
    }
}

pub(super) fn root(path: &Path) -> io::Result<File> {
    root_with(path, false)
}

pub(super) fn root_with(path: &Path, allow_non_surrogate_dir: bool) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .and_then(|file| directory(file, allow_non_surrogate_dir))
}

fn directory(file: File, allow_non_surrogate_dir: bool) -> io::Result<File> {
    let attrs = basic(&file)?.FileAttributes;
    if kind_for(&file, attrs, allow_non_surrogate_dir) == Kind::Folder {
        Ok(file)
    } else {
        Err(io::ErrorKind::NotADirectory.into())
    }
}

pub(super) fn child_with(
    dir: &File,
    name: &OsStr,
    allow_non_surrogate_dir: bool,
) -> io::Result<File> {
    open(dir, name, FILE_TRAVERSE, FILE_DIRECTORY_FILE)
        .and_then(|file| directory(file, allow_non_surrogate_dir))
}

pub(super) fn create_child(dir: &File, name: &OsStr) -> io::Result<File> {
    open_with(dir, name, FILE_TRAVERSE, FILE_DIRECTORY_FILE, FILE_CREATE)
        .and_then(|file| directory(file, false))
}

pub(super) fn create_file(dir: &File, name: &OsStr) -> io::Result<File> {
    open_with(
        dir,
        name,
        FILE_READ_DATA | FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES | DELETE,
        FILE_NON_DIRECTORY_FILE,
        FILE_CREATE,
    )
}

pub(super) fn read(dir: &File, name: &OsStr) -> io::Result<File> {
    open(dir, name, FILE_READ_DATA, 0)
}

pub(super) fn open_for_sync(dir: &File, name: &OsStr) -> io::Result<File> {
    open(
        dir,
        name,
        FILE_READ_DATA | FILE_WRITE_DATA,
        FILE_NON_DIRECTORY_FILE,
    )
}

pub(super) fn entry(dir: &File, name: &OsStr) -> io::Result<Stamp> {
    stamp(&open(dir, name, 0, 0)?)
}

pub(super) fn entry_with_links(dir: &File, name: &OsStr) -> io::Result<(Stamp, u64)> {
    let file = open(dir, name, 0, 0)?;
    stamp_with_links(&file)
}

fn open(dir: &File, name: &OsStr, access: u32, flags: u32) -> io::Result<File> {
    open_with(dir, name, access, flags, FILE_OPEN)
}

fn open_with(
    dir: &File,
    name: &OsStr,
    access: u32,
    flags: u32,
    disposition: u32,
) -> io::Result<File> {
    let mut name: Vec<u16> = name.encode_wide().collect();
    if name.iter().any(|&c| matches!(c, 0 | 47 | 58 | 92)) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let len = u16::try_from(name.len() * 2).map_err(|_| io::ErrorKind::InvalidInput)?;
    let name = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: name.as_mut_ptr(),
    };
    let attrs = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: dir.as_raw_handle(),
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    let mut handle = null_mut();
    let mut status = IO_STATUS_BLOCK::default();
    // The UTF-16 buffer, root and out parameters live through this synchronous call.
    let result = unsafe {
        NtCreateFile(
            &mut handle,
            access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attrs,
            &mut status,
            null(),
            FILE_ATTRIBUTE_NORMAL,
            SHARE,
            disposition,
            flags | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            null(),
            0,
        )
    };
    if result < 0 {
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(result) } as i32,
        ));
    }
    // A successful open transfers ownership of the handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}

fn basic(file: &File) -> io::Result<FILE_BASIC_INFO> {
    let mut info = FILE_BASIC_INFO::default();
    // The class and size match the writable output buffer.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&mut info as *mut FILE_BASIC_INFO).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(info)
    }
}

fn attribute_tag(file: &File) -> io::Result<FILE_ATTRIBUTE_TAG_INFO> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // The class and size match the writable output buffer.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&mut info as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(info)
    }
}

fn is_non_surrogate_dir_reparse(file: &File) -> bool {
    attribute_tag(file).is_ok_and(|info| {
        info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0
            && (info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
                || is_non_surrogate_reparse_tag(info.ReparseTag))
    })
}

fn kind_for(file: &File, attributes: u32, allow_non_surrogate_dir: bool) -> Kind {
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        if allow_non_surrogate_dir
            && attributes & FILE_ATTRIBUTE_DIRECTORY != 0
            && is_non_surrogate_dir_reparse(file)
        {
            Kind::Folder
        } else {
            Kind::Link
        }
    } else if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        Kind::Folder
    } else {
        Kind::File
    }
}

fn unsupported_info(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error().map(|code| code as u32),
        Some(ERROR_INVALID_FUNCTION | ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED)
    )
}

fn file_id(file: &File) -> io::Result<(u64, u128)> {
    let mut id = FILE_ID_INFO::default();
    // The class and size match the writable output buffer.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut id as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok != 0 {
        return Ok((
            id.VolumeSerialNumber,
            u128::from_le_bytes(id.FileId.Identifier),
        ));
    }
    let error = io::Error::last_os_error();
    if !unsupported_info(&error) {
        return Err(error);
    }
    let mut legacy = BY_HANDLE_FILE_INFORMATION::default();
    // FAT filesystems can supply a file index even without FileIdInfo.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut legacy) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = (u64::from(legacy.nFileIndexHigh) << 32) | u64::from(legacy.nFileIndexLow);
    Ok((u64::from(legacy.dwVolumeSerialNumber), u128::from(index)))
}

fn number_of_links(file: &File) -> io::Result<u64> {
    let mut info = FILE_STANDARD_INFO::default();
    // The class and size match the writable output buffer.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            (&mut info as *mut FILE_STANDARD_INFO).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    if ok != 0 {
        return Ok(u64::from(info.NumberOfLinks));
    }
    let error = io::Error::last_os_error();
    if !unsupported_info(&error) {
        return Err(error);
    }
    let mut legacy = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut legacy) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(u64::from(legacy.nNumberOfLinks))
}

pub(super) fn stamp(file: &File) -> io::Result<Stamp> {
    dir_stamp(file, false)
}

pub(super) fn dir_stamp(file: &File, allow_non_surrogate_dir: bool) -> io::Result<Stamp> {
    let basic = basic(file)?;
    Ok(Stamp {
        kind: kind_for(file, basic.FileAttributes, allow_non_surrogate_dir),
        id: file_id(file)?,
        len: file.metadata()?.len(),
        times: (basic.LastWriteTime, basic.ChangeTime, basic.CreationTime, 0),
    })
}

pub(super) fn stamp_with_links(file: &File) -> io::Result<(Stamp, u64)> {
    Ok((stamp(file)?, number_of_links(file)?))
}

pub(super) fn unlink(dir: &File, name: &OsStr, expected: Stamp) -> io::Result<()> {
    let entry = open(dir, name, DELETE, 0)?;
    verify(stamp(&entry)?, expected)?;
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
    };
    // Closing this handle removes the name even while other readers remain open.
    let ok = unsafe {
        SetFileInformationByHandle(
            entry.as_raw_handle(),
            FileDispositionInfoEx,
            (&info as *const FILE_DISPOSITION_INFO_EX).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if !unsupported_info(&error) {
        return Err(error);
    }
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // The verified entry was opened for deletion, and the input type matches the class.
    let ok = unsafe {
        SetFileInformationByHandle(
            entry.as_raw_handle(),
            FileDispositionInfo,
            (&info as *const FILE_DISPOSITION_INFO).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_open_matches_windows_filename_case() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("Recording.wav"), b"audio").unwrap();
        let dir = root(tmp.path()).unwrap();
        let expected = entry(&dir, OsStr::new("Recording.wav")).unwrap();
        assert_eq!(entry(&dir, OsStr::new("recording.wav")).unwrap(), expected);
    }

    #[test]
    fn bound_unlink_allows_parent_removal_with_a_reader_open() {
        use std::io::Read as _;

        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("meeting");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("meta"), b"meeting").unwrap();
        let dir = root(&folder).unwrap();
        let leaf = OsStr::new("meta");
        let mut reader = read(&dir, leaf).unwrap();
        unlink(&dir, leaf, entry(&dir, leaf).unwrap()).unwrap();
        drop(dir);
        std::fs::remove_dir(&folder).unwrap();
        let mut content = Vec::new();
        reader.read_to_end(&mut content).unwrap();
        assert_eq!(content, b"meeting");
    }

    #[test]
    fn non_surrogate_reparse_tag_excludes_symlinks_junctions_and_zero() {
        // Cloud placeholder tags (OneDrive Files On-Demand) do not set bit 29.
        assert!(is_non_surrogate_reparse_tag(0x9000_001A)); // IO_REPARSE_TAG_CLOUD
        assert!(is_non_surrogate_reparse_tag(0x9000_601A)); // IO_REPARSE_TAG_CLOUD_6
        // Name surrogates (symlinks, junctions / mount points) and zero fail closed.
        assert!(!is_non_surrogate_reparse_tag(0xA000_000C)); // IO_REPARSE_TAG_SYMLINK
        assert!(!is_non_surrogate_reparse_tag(0xA000_0003)); // IO_REPARSE_TAG_MOUNT_POINT
        assert!(!is_non_surrogate_reparse_tag(0));
    }

    #[test]
    fn bound_replace_file_atomically_replaces_an_open_destination() {
        use std::io::{Read as _, Write as _};
        use std::os::windows::fs::OpenOptionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("exports");
        std::fs::create_dir(&folder).unwrap();
        let target = folder.join("meeting.md");
        std::fs::write(&target, b"old version").unwrap();

        // Hold the existing destination open with delete sharing so replacement
        // exercises POSIX semantics through `NtSetInformationFile`.
        let mut reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(SHARE)
            .open(&target)
            .unwrap();
        let dir = root_with(&folder, true).unwrap();
        let scratch_name = OsStr::new(".broscribe-copy-test");
        let mut scratch = create_file(&dir, scratch_name).unwrap();
        scratch.write_all(b"new version").unwrap();
        replace_file(&dir, &scratch, scratch_name, OsStr::new("meeting.md")).unwrap();
        drop(scratch);

        assert_eq!(std::fs::read(&target).unwrap(), b"new version");
        assert!(!folder.join(scratch_name).exists());
        let mut old = Vec::new();
        reader.read_to_end(&mut old).unwrap();
        assert_eq!(old, b"old version");
    }

    #[test]
    fn bound_replace_file_handles_single_char_non_bmp_and_legacy_fallback() {
        use std::io::Write as _;

        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("exports");
        std::fs::create_dir(&folder).unwrap();
        let dir = root_with(&folder, true).unwrap();

        // Single UTF-16 code unit name (`x`, 2 bytes < struct size).
        let mut s1 = create_file(&dir, OsStr::new(".broscribe-copy-1")).unwrap();
        s1.write_all(b"short").unwrap();
        replace_file(&dir, &s1, OsStr::new(".broscribe-copy-1"), OsStr::new("x")).unwrap();
        drop(s1);
        assert_eq!(std::fs::read(folder.join("x")).unwrap(), b"short");

        // Non-BMP UTF-16 name containing a surrogate pair.
        let emoji_name = "note-\u{1F4DD}.md";
        let mut s2 = create_file(&dir, OsStr::new(".broscribe-copy-2")).unwrap();
        s2.write_all(b"emoji").unwrap();
        replace_file(
            &dir,
            &s2,
            OsStr::new(".broscribe-copy-2"),
            OsStr::new(emoji_name),
        )
        .unwrap();
        drop(s2);
        assert_eq!(std::fs::read(folder.join(emoji_name)).unwrap(), b"emoji");

        // Legacy `FileRenameInformation` fallback replacing an existing file.
        let legacy_target = folder.join("legacy.md");
        std::fs::write(&legacy_target, b"old legacy").unwrap();
        let mut s3 = create_file(&dir, OsStr::new(".broscribe-copy-3")).unwrap();
        s3.write_all(b"new legacy").unwrap();
        let legacy_utf16 = valid_leaf_utf16(OsStr::new("legacy.md")).unwrap();
        replace_file_with_class(&dir, &s3, &legacy_utf16, false).unwrap();
        drop(s3);
        assert_eq!(std::fs::read(&legacy_target).unwrap(), b"new legacy");
    }

    #[test]
    fn bound_replace_file_refuses_directory_and_reparse_leaf() {
        use std::io::Write as _;
        use std::os::windows::fs::symlink_file;

        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("exports");
        std::fs::create_dir(&folder).unwrap();
        let dir = root_with(&folder, true).unwrap();

        // Pre-existing directory must be refused.
        let subdir = folder.join("existing-dir");
        std::fs::create_dir(&subdir).unwrap();
        let mut scratch = create_file(&dir, OsStr::new(".broscribe-copy-dir")).unwrap();
        scratch.write_all(b"content").unwrap();
        let err = replace_file(
            &dir,
            &scratch,
            OsStr::new(".broscribe-copy-dir"),
            OsStr::new("existing-dir"),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(subdir.is_dir());
        drop(scratch);

        // Pre-existing file symlink must be refused, preserving both link and referent.
        let referent = tmp.path().join("referent.md");
        std::fs::write(&referent, b"untouched").unwrap();
        let link = folder.join("link.md");
        if symlink_file(&referent, &link).is_ok() {
            let mut scratch = create_file(&dir, OsStr::new(".broscribe-copy-link")).unwrap();
            scratch.write_all(b"replacement").unwrap();
            let err = replace_file(
                &dir,
                &scratch,
                OsStr::new(".broscribe-copy-link"),
                OsStr::new("link.md"),
            )
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            drop(scratch);
            assert!(
                std::fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "pre-existing symlink entry must survive"
            );
            assert_eq!(std::fs::read(&referent).unwrap(), b"untouched");
        }
    }
}
