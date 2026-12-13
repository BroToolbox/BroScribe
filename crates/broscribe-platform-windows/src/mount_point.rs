//! The reparse data of an NTFS junction (`REPARSE_DATA_BUFFER` with its
//! `MountPointReparseBuffer` arm). Pure byte work, built and unit-tested on
//! every OS; `junction` hands the result to `FSCTL_SET_REPARSE_POINT`.

/// `IO_REPARSE_TAG_MOUNT_POINT` (winnt.h).
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
/// `MAXIMUM_REPARSE_DATA_BUFFER_SIZE` (winnt.h).
const MAX_BUFFER: usize = 16 * 1024;
/// Bytes before the path buffer: the reparse header (8) and the mount-point
/// offsets (8).
const HEADER: usize = 16;
/// The reparse header alone: tag, data length, reserved.
const REPARSE_HEADER: usize = 8;

/// Why a target cannot be written as a junction's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refused {
    /// Not a local drive path (`X:\…` or `\\?\X:\…`): relative, UNC
    /// (`\\server\share`, `\\?\UNC\…`), a device or volume path. The caller
    /// falls back to a copy.
    NotLocalDrive,
    /// Longer than one reparse buffer holds.
    TooLong,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// `X:\` at the start of `path`, `X` an ASCII letter.
fn is_drive_absolute(path: &[u16]) -> bool {
    matches!(path, [letter, colon, slash, ..]
        if u8::try_from(*letter).is_ok_and(|b| b.is_ascii_alphabetic())
            && *colon == u16::from(b':')
            && *slash == u16::from(b'\\'))
}

/// The junction's names for the absolute `target`: the NT substitute name
/// (`\??\X:\…`) and the print name (`X:\…`). A verbatim `\\?\X:\…` maps to
/// `\??\X:\…` (the same, literal namespace) rather than gaining a second
/// prefix; everything but a local drive path is refused.
fn names(target: &[u16]) -> Result<(Vec<u16>, Vec<u16>), Refused> {
    let verbatim = wide(r"\\?\");
    let path = target.strip_prefix(verbatim.as_slice()).unwrap_or(target);
    if !is_drive_absolute(path) {
        return Err(Refused::NotLocalDrive);
    }
    let mut substitute = wide(r"\??\");
    substitute.extend_from_slice(path);
    Ok((substitute, path.to_vec()))
}

/// The complete reparse buffer of a junction to `target` (UTF-16, absolute
/// and already normalized: a plain path's `.`/`..` are not resolved here).
pub(crate) fn mount_point_buffer(target: &[u16]) -> Result<Vec<u8>, Refused> {
    let (substitute, print) = names(target)?;
    // Both names, each NUL-terminated.
    let names_len = (substitute.len() + 1 + print.len() + 1) * 2;
    if HEADER + names_len > MAX_BUFFER {
        return Err(Refused::TooLong);
    }
    let u16_of = |n: usize| u16::try_from(n).map_err(|_| Refused::TooLong);
    let mut buffer = Vec::with_capacity(HEADER + names_len);
    buffer.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buffer.extend_from_slice(&u16_of(HEADER - REPARSE_HEADER + names_len)?.to_le_bytes());
    buffer.extend_from_slice(&0u16.to_le_bytes());
    buffer.extend_from_slice(&0u16.to_le_bytes()); // substitute name offset
    buffer.extend_from_slice(&u16_of(substitute.len() * 2)?.to_le_bytes());
    buffer.extend_from_slice(&u16_of((substitute.len() + 1) * 2)?.to_le_bytes());
    buffer.extend_from_slice(&u16_of(print.len() * 2)?.to_le_bytes());
    for unit in substitute.iter().chain([&0]).chain(&print).chain([&0]) {
        buffer.extend_from_slice(&unit.to_le_bytes());
    }
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u16_at(buffer: &[u8], at: usize) -> usize {
        usize::from(u16::from_le_bytes([buffer[at], buffer[at + 1]]))
    }

    /// The substitute and print names a buffer holds, read back by offset.
    fn decode(buffer: &[u8]) -> (String, String) {
        assert_eq!(
            u32::from_le_bytes(buffer[..4].try_into().unwrap()),
            IO_REPARSE_TAG_MOUNT_POINT
        );
        assert_eq!(u16_at(buffer, 4), buffer.len() - REPARSE_HEADER);
        let name = |offset: usize, len: usize| {
            let bytes = &buffer[HEADER + offset..HEADER + offset + len];
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            String::from_utf16(&units).unwrap()
        };
        (
            name(u16_at(buffer, 8), u16_at(buffer, 10)),
            name(u16_at(buffer, 12), u16_at(buffer, 14)),
        )
    }

    fn encode(target: &str) -> Result<(String, String), Refused> {
        mount_point_buffer(&wide(target)).map(|b| decode(&b))
    }

    #[test]
    fn a_drive_path_gets_the_nt_prefix() {
        assert_eq!(
            encode(r"C:\Users\Ana\.agents\skills\broscribe"),
            Ok((
                r"\??\C:\Users\Ana\.agents\skills\broscribe".into(),
                r"C:\Users\Ana\.agents\skills\broscribe".into()
            ))
        );
    }

    #[test]
    fn a_verbatim_path_swaps_its_prefix_instead_of_gaining_one() {
        assert_eq!(
            encode(r"\\?\D:\very\long\skills"),
            Ok((
                r"\??\D:\very\long\skills".into(),
                r"D:\very\long\skills".into()
            ))
        );
    }

    #[test]
    fn unc_device_and_relative_paths_are_refused() {
        for target in [
            r"\\server\share\skills",
            r"\\?\UNC\server\share\skills",
            r"\\.\C:\skills",
            r"\??\C:\skills",
            r"\\?\Volume{0b1c}\skills",
            r"skills\broscribe",
            r"C:skills",
            r"/home/ana/skills",
        ] {
            assert_eq!(encode(target), Err(Refused::NotLocalDrive), "{target}");
        }
    }

    #[test]
    fn an_oversized_target_is_refused() {
        let long = format!(r"C:\{}", "a".repeat(MAX_BUFFER / 4));
        assert_eq!(encode(&long), Err(Refused::TooLong));
    }
}
