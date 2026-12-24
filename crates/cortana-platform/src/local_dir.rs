//! Resolve local disk paths without following network redirects.
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
};

use windows_sys::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FILE_OPEN, FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT,
            FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
        },
    },
    Win32::{
        Foundation::{
            INVALID_HANDLE_VALUE, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, UNICODE_STRING,
        },
        Storage::FileSystem::*,
        System::{
            IO::{DeviceIoControl, IO_STATUS_BLOCK},
            Ioctl::FSCTL_GET_REPARSE_POINT,
            SystemServices::{IO_REPARSE_TAG_MOUNT_POINT, IO_REPARSE_TAG_SYMLINK},
            WindowsProgramming::{DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE},
        },
    },
};

use super::{file_info, is_transparent_reparse_tag, matches_executable, reparse_tag, wide_path};

const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "expected a local disk path")
}

/// Remove a verbatim drive prefix only when the result fits in MAX_PATH.
pub fn strip_verbatim_disk(path: &Path) -> PathBuf {
    let name = path.as_os_str();
    if let Some([letter, b':', b'\\', ..]) = name.as_encoded_bytes().strip_prefix(br"\\?\")
        && letter.is_ascii_alphabetic()
    {
        let stripped: Vec<_> = name.encode_wide().skip(4).take(260).collect();
        if stripped.len() < 260 {
            return OsString::from_wide(&stripped).into();
        }
    }
    path.to_owned()
}

/// Whether a single Windows name is free of separators, streams and DOS devices.
pub fn is_local_path_component(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !name.is_empty()
        && !name.contains([':', '/', '\\', '\0'])
        && !name.ends_with([' ', '.'])
        && !matches!(
            base.as_str(),
            "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$"
        )
        && !(base.len() == 4
            && (base.starts_with("COM") || base.starts_with("LPT"))
            && base.as_bytes()[3].is_ascii_digit())
}

// Win32 folds ordinary drive paths before resolving even the drive itself.
// Validate discarded names too. Verbatim paths do not support dot traversal.
fn normalize(path: &Path) -> io::Result<PathBuf> {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return Err(invalid());
    };
    let verbatim = match prefix.kind() {
        Prefix::Disk(_) => false,
        Prefix::VerbatimDisk(_) => true,
        _ => return Err(invalid()),
    };
    if parts.next() != Some(Component::RootDir) {
        return Err(invalid());
    }
    let mut result = PathBuf::from(format!(r"{}\", prefix.as_os_str().display()));
    for component in parts {
        match component {
            Component::CurDir if !verbatim => {}
            Component::ParentDir if !verbatim => {
                result.pop();
            }
            Component::Normal(name) if is_local_path_component(name) => result.push(name),
            _ => return Err(invalid()),
        }
    }
    Ok(result)
}

// Never reparse a suffix as a standalone path: a drive prefix could replace the base.
fn append_components<'a>(
    base: &mut PathBuf,
    parts: impl Iterator<Item = Component<'a>>,
) -> io::Result<()> {
    for part in parts {
        match part {
            Component::Normal(name) if is_local_path_component(name) => base.push(name),
            _ => return Err(invalid()),
        }
    }
    Ok(())
}

/// Resolve an existing local directory without following a network mapping.
pub fn resolve_local_dir_no_network(path: &Path) -> io::Result<PathBuf> {
    resolve(path, true).map(|(path, _)| path)
}

/// Resolve an executable on a local disk without following its final reparse point.
/// Require an App Execution Alias for Store installations and an ordinary or
/// transparently filtered file otherwise. Return the resolved path for Win32.
pub fn resolve_local_executable_no_network(
    path: &Path,
    app_exec_alias: bool,
) -> io::Result<PathBuf> {
    let parent = path.parent().ok_or_else(invalid)?;
    let name = path.file_name().ok_or_else(invalid)?;
    // file_name returns only normal components, but folds trailing separators and "\.".
    if !is_local_path_component(name)
        || !path
            .as_os_str()
            .as_encoded_bytes()
            .ends_with(name.as_encoded_bytes())
    {
        return Err(invalid());
    }

    let (resolved_parent, dir) = resolve(parent, true)?;
    let child = open_child(&dir, name)?;
    let attrs = file_info(&child)?.dwFileAttributes;
    let tag = if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        reparse_tag(&child)?
    } else {
        0
    };
    if !matches_executable(attrs, tag, app_exec_alias) {
        return Err(invalid());
    }
    Ok(strip_verbatim_disk(&resolved_parent.join(name)))
}

/// Resolve a local file or directory, allowing a missing suffix below an existing
/// directory. Link and SUBST targets themselves must exist on a local disk.
pub fn resolve_local_path_no_network(path: &Path) -> io::Result<PathBuf> {
    resolve(path, false).map(|(path, _)| path)
}

// Keep the last existing component open. In directory mode this is always the
// requested directory, so callers can probe a child without reopening its path.
fn resolve(path: &Path, directory: bool) -> io::Result<(PathBuf, File)> {
    let mut path = normalize(path)?;
    let mut must_exist: usize = 0;
    'restart: for hop in 0..=32 {
        let mut parts = path.components();
        let Some(Component::Prefix(prefix)) = parts.next() else {
            return Err(invalid());
        };
        let device = match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                format!("{}:", char::from(letter))
            }
            Prefix::Verbatim(name) if hop > 0 && volume_name(name) => {
                name.to_string_lossy().into_owned()
            }
            _ => return Err(invalid()),
        };
        if parts.next() != Some(Component::RootDir) {
            return Err(invalid());
        }
        let target = dos_device(&device)?;
        if target.starts_with(r"\??\") {
            // A SUBST target can itself contain a junction. Do not open the
            // substituted root or call GetDriveType on it before expanding it.
            let mut expanded = substitute(&target)?;
            must_exist += expanded.components().skip(2).count();
            append_components(&mut expanded, parts)?;
            path = expanded;
            continue;
        }
        if !local_device(&target) {
            return Err(invalid());
        }
        let root = wide_path(Path::new(&format!(r"\\?\{device}\")))?;
        let mut current = if device.ends_with(':') {
            PathBuf::from(format!(r"{device}\"))
        } else {
            PathBuf::from(format!(r"\\?\{device}\"))
        };
        // SAFETY: root names a locally mapped disk and is NUL terminated.
        if !matches!(
            unsafe { GetDriveTypeW(root.as_ptr()) },
            DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_CDROM | DRIVE_RAMDISK
        ) {
            return Err(invalid());
        }
        // Open the verified device, not a potentially reassigned drive letter.
        let root = wide_path(Path::new(&format!(r"\\?\GLOBALROOT{target}\")))?;
        // SAFETY: root lives through the call. Only a successful handle is adopted.
        let mut dir = unsafe {
            let handle = CreateFileW(
                root.as_ptr(),
                FILE_READ_ATTRIBUTES,
                SHARE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            );
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            File::from_raw_handle(handle)
        };
        let mut visited = 0;
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err(invalid());
            };
            let child = match open_child(&dir, name) {
                Ok(child) => child,
                Err(error)
                    if !directory
                        && visited >= must_exist
                        && error.kind() == io::ErrorKind::NotFound =>
                {
                    let mut result = final_path(&dir)?;
                    append_components(&mut result, std::iter::once(part).chain(parts))?;
                    return Ok((result, dir));
                }
                Err(error) => return Err(error),
            };
            visited += 1;
            let attrs = file_info(&child)?.dwFileAttributes;
            if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                let tag = reparse_tag(&child)?;
                if !is_transparent_reparse_tag(tag) {
                    let mut expanded = link_target(&child, tag, &current)?;
                    // A link inside a required target must not make the rest optional.
                    must_exist =
                        expanded.components().skip(2).count() + must_exist.saturating_sub(visited);
                    append_components(&mut expanded, parts)?;
                    path = expanded;
                    continue 'restart;
                }
            }
            if attrs & FILE_ATTRIBUTE_DIRECTORY == 0
                && (directory || parts.clone().next().is_some())
            {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            current.push(name);
            dir = child;
        }
        return Ok((final_path(&dir)?, dir));
    }
    Err(invalid())
}

fn final_path(file: &File) -> io::Result<PathBuf> {
    let mut buf = vec![0; 32768];
    // Local mount points can refer to volumes with no drive letter.
    for format in [VOLUME_NAME_DOS, VOLUME_NAME_GUID] {
        // SAFETY: the output buffer holds the indicated number of UTF-16 units.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                format,
            )
        } as usize;
        if len > 0 && len < buf.len() {
            let path = PathBuf::from(OsString::from_wide(&buf[..len]));
            // In particular, never return a verbatim UNC path.
            let mut parts = path.components();
            let Some(Component::Prefix(prefix)) = parts.next() else {
                return Err(invalid());
            };
            match prefix.kind() {
                Prefix::VerbatimDisk(_) => {}
                Prefix::Verbatim(name) if volume_name(name) => {}
                _ => return Err(invalid()),
            }
            if parts.next() != Some(Component::RootDir)
                || !parts.all(
                    |part| matches!(part, Component::Normal(name) if is_local_path_component(name)),
                )
            {
                return Err(invalid());
            }
            return Ok(path);
        }
    }
    Err(invalid())
}

fn volume_name(name: &OsStr) -> bool {
    let s = name.to_string_lossy();
    s.len() == 44
        && s.starts_with("Volume{")
        && s.ends_with('}')
        && s[7..43].bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn dos_device(device: &str) -> io::Result<String> {
    let name = wide_path(Path::new(device))?;
    let mut buf = vec![0; 32768];
    // SAFETY: the name is terminated and buf holds the requested capacity.
    let len = unsafe { QueryDosDeviceW(name.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if len == 0 {
        return Err(invalid());
    }
    let first = buf[..len as usize]
        .split(|&c| c == 0)
        .next()
        .ok_or_else(invalid)?;
    String::from_utf16(first).map_err(|_| invalid())
}

fn local_device(target: &str) -> bool {
    [
        r"\Device\HarddiskVolume",
        r"\Device\CdRom",
        r"\Device\Ramdisk",
    ]
    .iter()
    .any(|prefix| {
        target
            .strip_prefix(prefix)
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn substitute(target: &str) -> io::Result<PathBuf> {
    let name = target.strip_prefix(r"\??\").ok_or_else(invalid)?;
    // Inspect raw names before Path::components can hide an interior '.'.
    let (device, suffix) = name.split_once('\\').ok_or_else(invalid)?;
    if !suffix
        .split('\\')
        .filter(|part| !part.is_empty())
        .all(|part| is_local_path_component(OsStr::new(part)))
    {
        return Err(invalid());
    }
    if device.len() == 2 && device.as_bytes()[0].is_ascii_alphabetic() && device.ends_with(':') {
        return Ok(name.into());
    }
    if volume_name(OsStr::new(device)) {
        return Ok(format!(r"\\?\{name}").into());
    }
    Err(invalid())
}

// CreateFileW's OPEN_REPARSE_POINT only protects the last component. Use
// its NT equivalent relative to the pinned parent so a concurrent rename
// cannot redirect an already checked ancestor while we open the next name.
fn open_child(parent: &File, name: &OsStr) -> io::Result<File> {
    let mut buf: Vec<_> = name.encode_wide().collect();
    let size = u16::try_from(buf.len() * 2).map_err(|_| invalid())?;
    let name = UNICODE_STRING {
        Length: size,
        MaximumLength: size,
        Buffer: buf.as_mut_ptr(),
    };
    let attrs = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        ObjectName: &name,
        RootDirectory: parent.as_raw_handle(),
        Attributes: OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    let mut handle = null_mut();
    // SAFETY: the parent, single-component name and outputs stay live for this
    // synchronous open. No kernel traversal of reparse points is requested.
    unsafe {
        let status = NtCreateFile(
            &mut handle,
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attrs,
            &mut IO_STATUS_BLOCK::default(),
            null(),
            0,
            SHARE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT | FILE_OPEN_FOR_BACKUP_INTENT | FILE_SYNCHRONOUS_IO_NONALERT,
            null(),
            0,
        );
        if status < 0 {
            return Err(io::Error::from_raw_os_error(
                RtlNtStatusToDosError(status) as i32
            ));
        }
        Ok(File::from_raw_handle(handle))
    }
}

fn link_target(file: &File, tag: u32, parent: &Path) -> io::Result<PathBuf> {
    // REPARSE_DATA_BUFFER has an 8-byte header, four u16 offsets/lengths
    // and (only for symbolic links) a u32 Flags before PathBuffer.
    let start = match tag {
        IO_REPARSE_TAG_MOUNT_POINT => 8,
        IO_REPARSE_TAG_SYMLINK => 10,
        _ => return Err(invalid()),
    };
    let mut buf = [0u16; MAXIMUM_REPARSE_DATA_BUFFER_SIZE as usize / 2];
    let mut bytes = 0;
    // SAFETY: file was opened synchronously without following the reparse point.
    unsafe {
        if DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_GET_REPARSE_POINT,
            null(),
            0,
            buf.as_mut_ptr().cast(),
            MAXIMUM_REPARSE_DATA_BUFFER_SIZE,
            &mut bytes,
            null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    if u32::from(buf[0]) | (u32::from(buf[1]) << 16) != tag
        || bytes < (start * 2) as u32
        || bytes != u32::from(buf[2]) + 8
        || (buf[4] | buf[5]) & 1 != 0
    {
        return Err(invalid());
    }
    let offset = start + usize::from(buf[4]) / 2;
    let name = buf[..bytes as usize / 2]
        .get(offset..offset + usize::from(buf[5]) / 2)
        .ok_or_else(invalid)?;
    let name = String::from_utf16(name).map_err(|_| invalid())?;
    if tag == IO_REPARSE_TAG_SYMLINK && buf[8] == 1 && buf[9] == 0 {
        return relative_target(parent, &name);
    }
    substitute(&name)
}

fn relative_target(parent: &Path, name: &str) -> io::Result<PathBuf> {
    if name.is_empty() || name.starts_with(['/', '\\']) || name.contains([':', '\0']) {
        return Err(invalid());
    }
    // Every ancestor in `parent` has already been verified not to be a link.
    let mut resolved = parent.to_path_buf();
    for component in Path::new(name).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if resolved.parent().is_some() {
                    resolved.pop();
                }
            }
            Component::Normal(part) if is_local_path_component(part) => resolved.push(part),
            _ => return Err(invalid()),
        }
    }
    Ok(resolved)
}

#[test]
fn only_local_device_mappings_and_substitutions_are_accepted() {
    for name in [
        r"\Device\Mup\server",
        r"\Device\LanmanRedirector\share",
        r"\Device\WebDavRedirector\share",
        r"\??\UNC\server\share",
        r"\\server\share",
        r"\Device\HarddiskVolume1\link",
    ] {
        assert!(!local_device(name));
        assert!(substitute(name).is_err());
    }
    assert!(local_device(r"\Device\HarddiskVolume12"));
    assert_eq!(substitute(r"\??\C:\dir").unwrap(), Path::new(r"C:\dir"));
    assert_eq!(
        relative_target(Path::new(r"C:\a\b"), r"..\target").unwrap(),
        Path::new(r"C:\a\target")
    );
    assert_eq!(
        relative_target(
            Path::new(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\a\b"),
            r"..\target"
        )
        .unwrap(),
        Path::new(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\a\target")
    );
}

#[test]
fn win32_folds_before_traversal_but_verbatim_paths_reject_dots() {
    for (input, expected) in [
        (r"X:\..\..", r"X:\"),
        (r"C:\a\link\..\b", r"C:\a\b"),
        (r"C:/a/./b/../c", r"C:\a\c"),
        (r"\\?\C:\ok", r"\\?\C:\ok"),
    ] {
        assert_eq!(normalize(Path::new(input)).unwrap(), Path::new(expected));
    }
    for input in [
        r"\\?\C:\.\file",
        r"\\?\C:\a\..\b",
        r"\\?\C:\a/b",
        r"C:relative",
        r"\\.\C:\a",
        r"\\server\share",
        r"\\?\UNC\server\share",
        "C:\\bad\0name",
        r"C:\a:D\..\ok",
        r"C:\bad.\..\ok",
        r"C:\bad \..\ok",
    ] {
        assert_eq!(
            normalize(Path::new(input)).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "{input}"
        );
    }
}

#[test]
fn suffixes_and_substitutions_cannot_redirect_or_name_devices() {
    for name in [
        r"D:\Windows",
        r"\Windows",
        ".",
        "..",
        "con",
        "nuL .txt",
        "AUX",
        "PRN",
        "CONIN$",
        "conout$.txt",
        "com0",
        "COM9.txt",
        "LPT0",
        "lpt9",
        "a:b",
        "name.",
        "name ",
    ] {
        let mut base = PathBuf::from(r"C:\base");
        assert!(
            append_components(&mut base, Path::new(name).components()).is_err(),
            "{name}"
        );
        assert_eq!(base, Path::new(r"C:\base"));
        if !matches!(name, "." | ".." | r"\Windows") {
            assert!(
                normalize(Path::new(&format!(r"C:\base\{name}\..\file"))).is_err(),
                "{name}"
            );
        }
    }
    for target in [
        r"\??\C:\a\.\b",
        r"\??\C:\..\b",
        r"\??\C:\dir\D:\file",
        r"\??\C:\NUL",
        r"\??\C:\a/b",
    ] {
        assert!(substitute(target).is_err(), "{target}");
    }
    assert!(is_local_path_component(OsStr::new("com10.txt")));
}

#[test]
fn strips_only_short_verbatim_drive_paths() {
    let short = format!(r"c:\{}", "🦀".repeat(128));
    let long = format!(r"\\?\{short}x");
    assert_eq!(
        strip_verbatim_disk(Path::new(&format!(r"\\?\{short}"))),
        Path::new(&short)
    );
    for path in [
        long.as_str(),
        r"\\?\UNC\server\share",
        r"\\?\C:relative",
        r"\\?\1:\file",
        r"C:\file",
    ] {
        assert_eq!(strip_verbatim_disk(Path::new(path)), Path::new(path));
    }
}
