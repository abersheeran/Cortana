use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

/// Creates the directory that will hold `path`.
pub(crate) fn create_parent(path: &Path) -> io::Result<()> {
    match path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        Some(parent) => fs::create_dir_all(parent),
        None => Ok(()),
    }
}

/// Creates the directory that will hold `path` and limits it to the owner (mode 0700).
pub(crate) fn create_private_parent(path: &Path) -> io::Result<()> {
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(());
    };
    fs::create_dir_all(parent)?;
    fs::set_permissions(parent, Permissions::from_mode(0o700))
}

/// Replaces `path` with `bytes` through a synced temporary file and a rename, so readers see
/// either the old or the new contents. Removes the temporary file on failure.
pub(crate) fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_through(path, bytes, |temp| File::create(temp))
}

/// [`replace`] for secrets: the file is readable and writable only by the owner (mode 0600)
/// from the moment it is created.
pub(crate) fn replace_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_through(path, bytes, |temp| {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(temp)?;
        // `mode` applies only to a new file, so narrow a leftover temporary file too.
        file.set_permissions(Permissions::from_mode(0o600))?;
        Ok(file)
    })
}

fn write_through(
    path: &Path,
    bytes: &[u8],
    create: impl Fn(&Path) -> io::Result<File>,
) -> io::Result<()> {
    let temp = side_path(path, ".tmp");
    let write = || {
        let mut file = create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    };
    let result = write();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// `path` with `suffix` appended to its file name.
pub(crate) fn side_path(path: &Path, suffix: &str) -> PathBuf {
    let mut side = path.as_os_str().to_owned();
    side.push(suffix);
    side.into()
}
