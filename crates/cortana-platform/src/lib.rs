//! OS primitives shared by the host and local extensions.
#![warn(missing_docs)]

#[cfg(windows)]
mod local_dir;
#[cfg(windows)]
pub use local_dir::{
    is_local_path_component, resolve_local_dir_no_network, resolve_local_executable_no_network,
    resolve_local_path_no_network, strip_verbatim_disk,
};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::{
    fs::{self, File, OpenOptions},
    io,
    path::Path,
};
#[cfg(windows)]
use std::{
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    ptr::null_mut,
};
#[cfg(windows)]
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::PSECURITY_DESCRIPTOR,
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_OPEN_REPARSE_POINT,
    },
};

/// Owner-only creation mode on Unix. On Windows inherit the parent directory's ACL.
pub fn private_options() -> OpenOptions {
    let mut opts = OpenOptions::new();
    #[cfg(unix)]
    opts.mode(0o600);
    #[cfg(windows)]
    opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    opts
}

/// Open a fresh file for private content. Restrict its ACL before writing any bytes.
pub fn create_private(path: &Path) -> io::Result<File> {
    #[cfg(windows)]
    return create_windows_file(path, true);
    #[cfg(unix)]
    {
        let file = private_options().create_new(true).write(true).open(path)?;
        if let Err(error) = protect(&file) {
            drop(file);
            let _ = fs::remove_file(path);
            return Err(error);
        }
        Ok(file)
    }
}

#[cfg(unix)]
fn protect(file: &File) -> io::Result<()> {
    file.set_permissions(fs::Permissions::from_mode(0o600))
}

#[cfg(any(windows, test))]
fn private_sddl(user_sid: &str, inherit: bool) -> String {
    let flags = if inherit { "OICI" } else { "" };
    // An elevated token can create objects owned by Administrators. Grant the
    // user's own SID access even when that group is deny-only under UAC.
    let user = match user_sid {
        "S-1-5-18" | "S-1-5-32-544" => String::new(),
        _ => format!("(A;{flags};FA;;;{user_sid})"),
    };
    format!("D:P{user}(A;{flags};FA;;;OW)(A;{flags};FA;;;SY)(A;{flags};FA;;;BA)")
}

#[cfg(windows)]
fn current_user_sid() -> io::Result<String> {
    use windows_sys::Win32::{
        Foundation::ERROR_INSUFFICIENT_BUFFER,
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    struct SidString(*mut u16);
    impl Drop for SidString {
        fn drop(&mut self) {
            // SAFETY: ConvertSidToStringSidW transfers this allocation to us.
            unsafe { LocalFree(self.0.cast()) };
        }
    }

    let mut token = null_mut();
    // SAFETY: OpenProcessToken returns a fresh handle on success. OwnedHandle
    // takes sole ownership and calls CloseHandle on every return path.
    let token = unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        OwnedHandle::from_raw_handle(token)
    };
    let mut needed = 0;
    // SAFETY: a null output buffer of length zero queries the required size.
    if unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut needed) }
        != 0
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
        return Err(error);
    }
    if (needed as usize) < size_of::<TOKEN_USER>() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut buf = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
    let mut wide = null_mut();
    // SAFETY: buf is pointer-aligned and holds at least needed bytes. The SID
    // belongs to buf and is converted before that buffer is dropped.
    unsafe {
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let sid = (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        if ConvertSidToStringSidW(sid, &mut wide) == 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let wide = SidString(wide);
    // SAFETY: the converted SID is NUL-terminated and owned by wide.
    unsafe { windows::core::PCWSTR(wide.0).to_string() }
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(windows)]
struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

#[cfg(windows)]
impl SecurityDescriptor {
    fn new(inherit: bool) -> io::Result<Self> {
        Self::from_sddl(&private_sddl(&current_user_sid()?, inherit))
    }

    fn from_sddl(sddl: &str) -> io::Result<Self> {
        use windows_sys::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
        };
        let wide: Vec<_> = sddl.encode_utf16().chain([0]).collect();
        let mut descriptor = null_mut();
        // SAFETY: wide is NUL-terminated. On success we own the descriptor.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(descriptor))
    }

    fn attributes(&self) -> windows_sys::Win32::Security::SECURITY_ATTRIBUTES {
        use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

#[cfg(windows)]
impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: the conversion allocated this descriptor with LocalAlloc.
        unsafe { LocalFree(self.0) };
    }
}

#[cfg(windows)]
fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(path.as_os_str().encode_wide().chain([0]).collect())
}

#[cfg(windows)]
fn volume_supports_acls(file: &File) -> io::Result<bool> {
    use windows_sys::Win32::{
        Storage::FileSystem::GetVolumeInformationByHandleW,
        System::SystemServices::FILE_PERSISTENT_ACLS,
    };
    let mut flags = 0;
    // SAFETY: the handle is live and only the flags output is requested.
    if unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            null_mut(),
            0,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(flags & FILE_PERSISTENT_ACLS != 0)
}

#[cfg(any(windows, test))]
fn require_private_acl(persistent: bool) -> io::Result<()> {
    if !persistent {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "private storage requires persistent ACLs",
        ));
    }
    Ok(())
}

/// Create an ordinary document's replacement with a protected DACL where
/// available. Never use this for private application data.
#[cfg(windows)]
pub fn create_document_temp(path: &Path) -> io::Result<File> {
    create_windows_file(path, false)
}

#[cfg(windows)]
fn create_windows_file(path: &Path, private: bool) -> io::Result<File> {
    use windows_sys::Win32::{
        Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL},
    };
    let wide = wide_path(path)?;
    let desc = SecurityDescriptor::new(false)?;
    // SAFETY: the path and descriptor live through creation. No handle is
    // shared, inherited or adopted on failure.
    let file = unsafe {
        let handle = CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE,
            0,
            &desc.attributes(),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        File::from_raw_handle(handle)
    };
    if private && let Err(error) = volume_supports_acls(&file).and_then(require_private_acl) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(file)
}

#[cfg(windows)]
fn attributes_handle(path: &Path, access: u32) -> io::Result<File> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_READ_ATTRIBUTES,
    };
    File::options()
        .access_mode(FILE_READ_ATTRIBUTES | access)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// Create one new private directory, failing if it already exists or its
/// filesystem cannot enforce an inheritable protected DACL.
#[cfg(windows)]
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    create_directory(path, SecurityDescriptor::new(true)?)
}

/// Return a stable local directory identity. Refuse links and junctions.
#[cfg(windows)]
pub fn directory_identity(path: &Path) -> io::Result<(u32, u64)> {
    let dir = attributes_handle(path, 0)?;
    let info = file_info(&dir)?;
    if info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
        != FILE_ATTRIBUTE_DIRECTORY
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(identity(&info))
}

/// Create a directory inheritable only by the current user. Some native
/// stores reject even the Administrators and OWNER RIGHTS entries of our
/// normal private DACL. Never weaken an existing directory to make it fit.
#[cfg(windows)]
pub fn create_user_only_dir(path: &Path) -> io::Result<()> {
    let sid = current_user_sid()?;
    let desc = SecurityDescriptor::from_sddl(&format!("D:P(A;OICI;FA;;;{sid})"))?;
    create_directory(path, desc)
}

#[cfg(windows)]
fn create_directory(path: &Path, desc: SecurityDescriptor) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
    let wide = wide_path(path)?;
    // SAFETY: the terminated name and the descriptor outlive the call.
    if unsafe { CreateDirectoryW(wide.as_ptr(), &desc.attributes()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let result = attributes_handle(path, 0).and_then(|dir| {
        if file_info(&dir)?.dwFileAttributes
            & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
            != FILE_ATTRIBUTE_DIRECTORY
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        require_private_acl(volume_supports_acls(&dir)?)
    });
    if result.is_err() {
        let _ = fs::remove_dir(path);
    }
    result
}

/// Restrict an existing application-owned directory or single-link file.
/// Reject reparse points before changing the descriptor on the same handle.
#[cfg(windows)]
pub fn restrict_private(path: &Path, directory: bool) -> io::Result<()> {
    use windows_sys::Win32::{
        Security::{
            DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SetKernelObjectSecurity,
        },
        Storage::FileSystem::WRITE_DAC,
    };
    let file = attributes_handle(path, WRITE_DAC)?;
    let info = file_info(&file)?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) != directory
        || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (!directory && info.nNumberOfLinks != 1)
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    require_private_acl(volume_supports_acls(&file)?)?;
    let desc = SecurityDescriptor::new(directory)?;
    // SAFETY: both the validated handle and the descriptor remain live.
    if unsafe {
        SetKernelObjectSecurity(
            file.as_raw_handle(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            desc.0,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Replace an existing document without discarding its Windows DACL.
#[cfg(windows)]
pub fn replace_document(temp: &Path, path: &Path) -> io::Result<()> {
    use std::ptr::null;
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
    let (to, from) = (wide_path(path)?, wide_path(temp)?);
    // The temp is in the same directory. Only a known non-ACL volume may
    // bypass the ACL merge. A failed query or merge is always fatal.
    if !volume_supports_acls(&attributes_handle(temp, 0)?)? {
        return fs::rename(temp, path);
    }
    // SAFETY: both paths are NUL-terminated with no embedded NUL.
    if unsafe { ReplaceFileW(to.as_ptr(), from.as_ptr(), null(), 0, null(), null()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Read an ordinary file without following a final symlink or link reparse point.
pub fn read_regular(path: &Path) -> io::Result<File> {
    let mut opts = File::options();
    #[cfg(unix)]
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(windows)]
    opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    let probe = opts.read(true).open(path)?;
    #[cfg(windows)]
    return checked_regular(probe, || File::open(path));
    #[cfg(unix)]
    {
        if !probe.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular file",
            ));
        }
        Ok(probe)
    }
}

#[cfg(any(windows, test))]
fn is_transparent_reparse_tag(tag: u32) -> bool {
    // Only Cloud Files (CLOUD through CLOUD_F) and CompactOS (WOF).
    (tag & !0x0000_F000) == 0x9000_001A || tag == 0x8000_0017
}

// Mirror the Win32 flags for offline tests on other platforms.
#[cfg(all(test, not(windows)))]
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
#[cfg(all(test, not(windows)))]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

#[cfg(any(windows, test))]
fn matches_executable(attrs: u32, tag: u32, app_exec_alias: bool) -> bool {
    const IO_REPARSE_TAG_APPEXECLINK: u32 = 0x8000_001B;
    if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
        return false;
    }
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return !app_exec_alias;
    }
    if app_exec_alias {
        tag == IO_REPARSE_TAG_APPEXECLINK
    } else {
        is_transparent_reparse_tag(tag)
    }
}

#[cfg(windows)]
fn reparse_tag(file: &File) -> io::Result<u32> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_TAG_INFO, FileAttributeTagInfo, GetFileInformationByHandleEx,
    };
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: the output type and size match FileAttributeTagInfo.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(info.ReparseTag)
}

#[cfg(windows)]
fn checked_regular(probe: File, reopen: impl FnOnce() -> io::Result<File>) -> io::Result<File> {
    let meta = probe.metadata()?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        if !meta.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        return Ok(probe);
    }
    if meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
        || !is_transparent_reparse_tag(reparse_tag(&probe)?)
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }

    // Keep the probe open to pin the file ID while the filter hydrates the file.
    // Reopening must never create or truncate a replacement at the same name.
    let expected = file_identity(&probe)?;
    let hydrated = reopen()?;
    let hydrated_meta = hydrated.metadata()?;
    if !hydrated_meta.is_file()
        || (hydrated_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && !is_transparent_reparse_tag(reparse_tag(&hydrated)?))
        || file_identity(&hydrated)? != expected
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(hydrated)
}

#[cfg(windows)]
fn file_info(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the file owns the live handle and info is writable.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

#[cfg(windows)]
fn identity(info: &BY_HANDLE_FILE_INFORMATION) -> (u32, u64) {
    (
        info.dwVolumeSerialNumber,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    )
}

#[cfg(windows)]
fn file_identity(file: &File) -> io::Result<(u32, u64)> {
    Ok(identity(&file_info(file)?))
}

/// Metadata captured without requesting file data or hydrating a placeholder.
#[cfg(any(test, windows))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RegularFileInfo {
    volume_serial: u32,
    file_index: u64,
    /// Logical size in bytes.
    pub size: u64,
    creation_time: u64,
    last_write_time: u64,
    change_time: i64,
    links: u32,
    cloud_placeholder: bool,
}

#[cfg(any(test, windows))]
impl RegularFileInfo {
    /// Compare the approved identity after opening data. Cloud hydration may
    /// change the placeholder attributes and change time, never the data version.
    pub fn matches_after_read(&self, current: Self) -> bool {
        let mut expected = *self;
        if self.cloud_placeholder {
            expected.cloud_placeholder = current.cloud_placeholder;
            expected.change_time = current.change_time;
        }
        current == expected
    }
}

/// Inspect a regular file using only a non-following attributes handle.
#[cfg(windows)]
pub fn inspect_regular(path: &Path) -> io::Result<RegularFileInfo> {
    regular_file_info(&attributes_handle(path, 0)?)
}

/// Read the identity and timestamps from an already open regular file.
#[cfg(windows)]
pub fn regular_file_info(file: &File) -> io::Result<RegularFileInfo> {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
        FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_BASIC_INFO, FILE_TYPE_DISK, FileBasicInfo,
        GetFileInformationByHandleEx, GetFileType,
    };
    let info = file_info(file)?;
    let attrs = info.dwFileAttributes;
    // SAFETY: file owns the handle throughout the query.
    if attrs & FILE_ATTRIBUTE_DIRECTORY != 0
        || unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let cloud_placeholder = attrs
        & (FILE_ATTRIBUTE_OFFLINE
            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
            | FILE_ATTRIBUTE_RECALL_ON_OPEN)
        != 0;
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        let tag = reparse_tag(file)?;
        if !is_transparent_reparse_tag(tag) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: the buffer and size correspond to FileBasicInfo.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&raw mut basic).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let (volume_serial, file_index) = identity(&info);
    let join = |high: u32, low: u32| (u64::from(high) << 32) | u64::from(low);
    Ok(RegularFileInfo {
        volume_serial,
        file_index,
        size: join(info.nFileSizeHigh, info.nFileSizeLow),
        creation_time: join(
            info.ftCreationTime.dwHighDateTime,
            info.ftCreationTime.dwLowDateTime,
        ),
        last_write_time: join(
            info.ftLastWriteTime.dwHighDateTime,
            info.ftLastWriteTime.dwLowDateTime,
        ),
        change_time: basic.ChangeTime,
        links: info.nNumberOfLinks,
        cloud_placeholder,
    })
}

/// Check the hard-link count of the open file, without reopening its name.
pub fn is_single_link(file: &File) -> io::Result<bool> {
    #[cfg(windows)]
    return Ok(file_info(file)?.nNumberOfLinks == 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(file.metadata()?.nlink() == 1)
    }
}

/// Return the volume and file index of a regular Windows file with one link.
/// The metadata comes from the live handle so a replaced name cannot redirect it.
#[cfg(windows)]
pub fn single_link_identity(file: &File) -> io::Result<(u32, u64)> {
    let info = file_info(file)?;
    if info.nNumberOfLinks != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected one hard link",
        ));
    }
    Ok(identity(&info))
}

/// Create missing directories with mode 0700 on Unix or a protected, inheritable
/// private DACL on Windows. Leave permissions on existing directories untouched.
pub fn private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(path);
    #[cfg(windows)]
    {
        if path.as_os_str().is_empty() {
            return Ok(());
        }
        let mut missing = Vec::new();
        for dir in path.ancestors() {
            if dir.as_os_str().is_empty() {
                break;
            }
            match fs::symlink_metadata(dir) {
                Ok(meta) if meta.is_dir() => break,
                Ok(meta) => {
                    if meta.is_symlink() {
                        match fs::metadata(dir) {
                            Ok(target) if target.is_dir() => break,
                            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                                return Err(error);
                            }
                            _ => {}
                        }
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "path exists and is not a directory",
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => missing.push(dir),
                Err(error) => return Err(error),
            }
        }
        if missing.is_empty() {
            return Ok(());
        }

        for dir in missing.into_iter().rev() {
            if let Err(error) = create_private_dir(dir) {
                if error.kind() == io::ErrorKind::AlreadyExists
                    && fs::metadata(dir).is_ok_and(|meta| meta.is_dir())
                {
                    continue;
                }
                return Err(error);
            }
        }
        Ok(())
    }
}

/// Return a handle suitable for locking a cache. Windows locks byte ranges
/// on ordinary files only, so keep a stable sidecar outside the prune set.
pub fn directory_lock_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    return File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    #[cfg(windows)]
    {
        writable_lock(&lock_path(path)?)
    }
}

#[cfg(windows)]
fn lock_path(path: &Path) -> io::Result<std::path::PathBuf> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut name = path
        .file_name()
        .ok_or(io::ErrorKind::InvalidInput)?
        .to_owned();
    let dir = attributes_handle(path, 0)?;
    let meta = dir.metadata()?;
    if !meta.is_dir()
        || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && !is_transparent_reparse_tag(reparse_tag(&dir)?))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    name.push(".lock");
    Ok(parent.join(name))
}

#[cfg(windows)]
fn writable_lock(name: &Path) -> io::Result<File> {
    let probe = private_options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(name)?;
    checked_regular(probe, || File::options().read(true).write(true).open(name))
}

/// Acquire a shared sidecar lock for a cache reader. A read-only parent
/// without a sidecar cannot create one, so allow an unlocked read there.
#[cfg(windows)]
pub fn directory_lock_file_readonly(path: &Path) -> io::Result<Option<File>> {
    let name = lock_path(path)?;
    let file = match read_regular(&name) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => match writable_lock(&name) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                match read_regular(&name) {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        },
        Err(error) => return Err(error),
    };
    file.lock_shared()?;
    Ok(Some(file))
}

/// A process tree owned by a Windows job.
#[cfg(windows)]
pub type JobChild = Box<dyn process_wrap::tokio::ChildWrapper>;

/// Wait for the job leader and terminate descendants before they can hold
/// inherited pipes open. Drain the pipes concurrently with this future.
#[cfg(windows)]
pub async fn wait_job_leader(mut child: JobChild) -> io::Result<std::process::ExitStatus> {
    let status = child.inner_mut().wait().await;
    let _ = child.start_kill();
    drop(child);
    status
}

/// Assign the child before it runs, suppress console windows, and terminate
/// remaining descendants when the job is dropped, even on cancellation.
#[cfg(windows)]
pub fn job(command: tokio::process::Command) -> process_wrap::tokio::CommandWrap {
    use process_wrap::tokio::{CommandWrap, CreationFlags, JobObject, KillOnDrop};
    use windows::Win32::System::Threading::CREATE_NO_WINDOW;
    let mut wrapped = CommandWrap::from(command);
    wrapped
        .wrap(CreationFlags(CREATE_NO_WINDOW))
        .wrap(JobObject)
        .wrap(KillOnDrop);
    wrapped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_dacl_includes_the_user_once_and_only_directories_propagate_it() {
        let user = "S-1-5-21-1-2-3-1001";
        for (inherit, explicit, common) in [
            (
                false,
                "(A;;FA;;;S-1-5-21-1-2-3-1001)",
                "(A;;FA;;;OW)(A;;FA;;;SY)(A;;FA;;;BA)",
            ),
            (
                true,
                "(A;OICI;FA;;;S-1-5-21-1-2-3-1001)",
                "(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)",
            ),
        ] {
            assert_eq!(
                private_sddl(user, inherit),
                format!("D:P{explicit}{common}")
            );
            for sid in ["S-1-5-18", "S-1-5-32-544"] {
                assert_eq!(private_sddl(sid, inherit), format!("D:P{common}"));
            }
        }
    }

    #[test]
    fn private_storage_fails_closed_without_persistent_acls() {
        assert_eq!(
            require_private_acl(false).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        require_private_acl(true).unwrap();
    }

    #[test]
    fn only_placeholder_hydration_can_change_the_change_time() {
        let regular = RegularFileInfo {
            volume_serial: 1,
            file_index: 2,
            size: 3,
            creation_time: 4,
            last_write_time: 5,
            change_time: 6,
            links: 1,
            cloud_placeholder: false,
        };
        let cloud = RegularFileInfo {
            cloud_placeholder: true,
            ..regular
        };
        let hydrated = RegularFileInfo {
            change_time: 7,
            ..regular
        };
        assert_ne!(cloud, hydrated);
        assert!(cloud.matches_after_read(hydrated));
        assert!(!regular.matches_after_read(hydrated));
        for changed in [
            RegularFileInfo {
                volume_serial: 2,
                ..hydrated
            },
            RegularFileInfo {
                file_index: 3,
                ..hydrated
            },
            RegularFileInfo {
                size: 4,
                ..hydrated
            },
            RegularFileInfo {
                creation_time: 5,
                ..hydrated
            },
            RegularFileInfo {
                last_write_time: 6,
                ..hydrated
            },
            RegularFileInfo {
                links: 2,
                ..hydrated
            },
        ] {
            assert!(!cloud.matches_after_read(changed));
        }
    }

    #[test]
    fn executable_probes_distinguish_local_files_from_store_aliases() {
        let reparse = FILE_ATTRIBUTE_REPARSE_POINT;
        for (attrs, tag, local, alias) in [
            (0x80, 0, true, false),               // NORMAL
            (0x80, 0x8000_001B, true, false),     // tag alone is insufficient
            (reparse, 0x8000_0017, true, false),  // WOF
            (reparse, 0x9000_001A, true, false),  // CLOUD
            (reparse, 0x9000_F01A, true, false),  // CLOUD_F
            (reparse, 0x8000_001B, false, true),  // APPEXECLINK
            (reparse, 0xA000_000C, false, false), // SYMLINK
            (reparse, 0xA000_0003, false, false), // MOUNT_POINT
            (reparse, 0, false, false),
        ] {
            assert_eq!(matches_executable(attrs, tag, false), local, "{tag:#x}");
            assert_eq!(matches_executable(attrs, tag, true), alias, "{tag:#x}");
            for app_exec_alias in [false, true] {
                assert!(!matches_executable(
                    attrs | FILE_ATTRIBUTE_DIRECTORY,
                    tag,
                    app_exec_alias
                ));
            }
        }
    }

    #[test]
    fn only_cloud_files_and_wof_are_transparent() {
        for variant in 0..=0xf {
            assert!(is_transparent_reparse_tag(0x9000_001A | (variant << 12)));
        }
        assert!(is_transparent_reparse_tag(0x8000_0017));
        for tag in [
            0xA000_000C, // SYMLINK
            0xA000_0003, // MOUNT_POINT
            0xA000_001D, // LX_SYMLINK
            0xA000_0019, // GLOBAL_REPARSE
            0x8000_001B, // APPEXECLINK
            0x8000_0023, // AF_UNIX
            0x8000_0024, // LX_FIFO
            0x8000_0015, // FILE_PLACEHOLDER
            0x8000_0013, // DEDUP
            0x9001_001A,
            0x9000_001B,
            0,
            u32::MAX,
        ] {
            assert!(!is_transparent_reparse_tag(tag), "{tag:#010x}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_restricts_only_new_directories() {
        struct Guard(std::path::PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let parent =
            Guard(std::env::temp_dir().join(format!("cortana-mode-{}", std::process::id())));
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        fs::create_dir(&parent.0).unwrap();
        fs::set_permissions(&parent.0, fs::Permissions::from_mode(0o755)).unwrap();
        private_dir(&parent.0).unwrap();
        assert_eq!(mode(&parent.0), 0o755);
        let child = parent.0.join("new");
        let nested = child.join("nested");
        private_dir(&nested).unwrap();
        assert_eq!(mode(&parent.0), 0o755);
        assert_eq!(mode(&child), 0o700);
        assert_eq!(mode(&nested), 0o700);
    }
}
