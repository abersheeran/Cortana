use std::{
    fs::{self, File, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use cortana_core::ToolError;

use crate::{MAX_BYTES, Output};

pub(super) fn non_regular() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "Expected a regular file.")
}

pub(super) fn open_regular(path: &Path) -> io::Result<(File, fs::Metadata)> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(non_regular());
    }
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(non_regular());
    }
    Ok((file, metadata))
}

pub(super) fn replace(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Expected a file path."))?;
    let (temp, mut file) = loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(".cortana-file-{}-{id}.tmp", std::process::id()));
        if temp == path {
            continue;
        }
        let mut options = File::options();
        options.write(true).create_new(true);
        if mode.is_some() {
            options.mode(0o600);
        }
        match options.open(&temp) {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let result = (|| {
        file.write_all(bytes)?;
        if let Some(mode) = mode {
            file.set_permissions(Permissions::from_mode(mode))?;
        }
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

pub(super) fn write(display: &Path, path: &Path, content: &str) -> Result<Output, ToolError> {
    let (operation, mode) = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            ("Overwrote", Some(metadata.permissions().mode() & 0o7777))
        }
        Ok(_) => return Err(non_regular().into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or("Expected a file path.")?;
            fs::create_dir_all(parent)?;
            ("Created", None)
        }
        Err(error) => return Err(error.into()),
    };
    replace(path, content.as_bytes(), mode)?;
    let bytes = content.len();
    let lines = content.lines().count();
    Ok(Output::new(
        display,
        format!("{operation} {bytes} bytes, {lines} lines."),
        "text",
    )
    .stat("bytes", bytes)
    .stat("lines", lines))
}

pub(super) fn read_text(path: &Path) -> Result<(String, fs::Metadata), ToolError> {
    let (file, metadata) = open_regular(path)?;
    let too_large = "File exceeds the 10 MiB edit limit.";
    if metadata.len() > MAX_BYTES as u64 {
        return Err(too_large.into());
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Err(too_large.into());
    }
    let text = String::from_utf8(bytes).map_err(|_| "File is not valid UTF-8.")?;
    Ok((text, metadata))
}

pub(super) fn replacement(
    text: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<(String, usize), ToolError> {
    if old.is_empty() || old == new {
        return Err("Expected nonempty old_text and a different new_text.".into());
    }
    let Some(first) = text.find(old) else {
        return Err("old_text was not found.".into());
    };
    let replacements = if replace_all {
        text.match_indices(old).count()
    } else {
        // Move past one Unicode scalar, so matches overlapping the first one still count.
        let next = first + old.chars().next().expect("old_text is nonempty").len_utf8();
        if text[next..].contains(old) {
            return Err(
                "old_text matched more than once. Provide more context or set replace_all.".into(),
            );
        }
        1
    };
    let unchanged = text.len() - old.len() * replacements;
    if new.len() > (MAX_BYTES - unchanged) / replacements {
        return Err("The result exceeds the 10 MiB edit limit.".into());
    }
    Ok((text.replacen(old, new, replacements), replacements))
}

pub(super) fn edit(
    display: &Path,
    path: &Path,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<Output, ToolError> {
    let (text, metadata) = read_text(path)?;
    let (edited, replacements) = replacement(&text, old, new, replace_all)?;
    replace(
        path,
        edited.as_bytes(),
        Some(metadata.permissions().mode() & 0o7777),
    )?;
    let bytes = edited.len();
    let lines = edited.lines().count();
    Ok(Output::new(
        display,
        format!("Replaced {replacements} occurrence(s); {bytes} bytes, {lines} lines."),
        "text",
    )
    .stat("bytes", bytes)
    .stat("lines", lines)
    .stat("replacements", replacements))
}
