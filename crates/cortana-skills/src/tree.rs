use std::{
    io::{self, Read, Write},
    path::Path,
};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, File, MetadataExt, OpenOptions, Permissions, PermissionsExt},
};
use cortana_core::BoxError;
use sha2::{Digest, Sha256};

pub(crate) const SKILL_FILE: &str = "SKILL.md";
const MAX_FILES: usize = 500;
const MAX_BYTES: usize = 20 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 2_000_000;

pub(crate) struct SkillFile {
    pub(crate) path: String,
    pub(crate) bytes: Vec<u8>,
    pub(crate) executable: bool,
}

impl SkillFile {
    pub(crate) fn text(&self) -> Option<&str> {
        std::str::from_utf8(&self.bytes)
            .ok()
            .filter(|text| !text.contains('\0'))
    }
}

#[derive(Default)]
pub(crate) struct Tree {
    pub(crate) files: Vec<SkillFile>,
    dirs: Vec<String>,
    bytes: usize,
    text_bytes: usize,
}

impl Tree {
    pub(crate) fn read(dir: &Dir, skip_root_git: bool) -> Result<Self, BoxError> {
        let mut tree = Self::default();
        tree.walk(dir, "", skip_root_git)?;
        tree.files.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(tree)
    }

    fn walk(&mut self, dir: &Dir, prefix: &str, skip_git: bool) -> Result<(), BoxError> {
        for entry in dir.entries()? {
            let name = entry?
                .file_name()
                .into_string()
                .map_err(|name| format!("skill 的文件名必须是 UTF-8：{name:?}"))?;
            let path = format!("{prefix}{name}");
            let metadata = dir.symlink_metadata(&name)?;
            if metadata.is_dir() {
                if skip_git && name == ".git" {
                    continue;
                }
                self.dirs.push(path.clone());
                self.walk(&dir.open_dir_nofollow(&name)?, &format!("{path}/"), false)?;
            } else if metadata.is_file() {
                self.read_file(dir, &name, path)?;
            } else {
                return Err(format!("skill 含符号链接或特殊文件：{path:?}").into());
            }
        }
        Ok(())
    }

    fn read_file(&mut self, dir: &Dir, name: &str, path: String) -> Result<(), BoxError> {
        if self.files.len() == MAX_FILES {
            return Err(format!("skill 超过 {MAX_FILES} 个文件上限").into());
        }
        let file = open_regular(dir, name)?;
        let metadata = file.metadata()?;
        let remaining = MAX_BYTES - self.bytes;
        let too_large = || format!("skill 总大小超过 20 MiB（{path:?}）");
        if metadata.len() > remaining as u64 {
            return Err(too_large().into());
        }
        let mut bytes = Vec::new();
        file.take((remaining + 1) as u64).read_to_end(&mut bytes)?;
        if bytes.len() > remaining {
            return Err(too_large().into());
        }
        let file = SkillFile {
            path,
            bytes,
            executable: metadata.mode() & 0o111 != 0,
        };
        self.bytes += file.bytes.len();
        if file.text().is_some() {
            self.text_bytes += file.bytes.len();
            if self.text_bytes > MAX_TEXT_BYTES {
                return Err(format!(
                    "skill 的文本文件总大小超过 2,000,000 字节（{:?}）",
                    file.path
                )
                .into());
            }
        }
        self.files.push(file);
        Ok(())
    }

    pub(crate) fn copy_to(&self, dir: &Dir) -> io::Result<()> {
        for path in &self.dirs {
            dir.create_dir(path)?;
        }
        for file in &self.files {
            let mode = if file.executable { 0o755 } else { 0o644 };
            let mut output =
                dir.open_with(&file.path, OpenOptions::new().write(true).create_new(true))?;
            output.write_all(&file.bytes)?;
            output.set_permissions(Permissions::from_mode(mode))?;
        }
        Ok(())
    }

    pub(crate) fn digest(&self) -> String {
        let mut hash = Sha256::new();
        for file in &self.files {
            hash.update((file.path.len() as u64).to_be_bytes());
            hash.update(file.path.as_bytes());
            hash.update([u8::from(file.executable)]);
            hash.update((file.bytes.len() as u64).to_be_bytes());
            hash.update(&file.bytes);
        }
        hash.finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    pub(crate) fn file(&self, path: &str) -> Option<&SkillFile> {
        self.files
            .binary_search_by(|file| file.path.as_str().cmp(path))
            .ok()
            .map(|index| &self.files[index])
    }
}

pub(crate) fn open_regular(dir: &Dir, name: impl AsRef<Path>) -> io::Result<File> {
    let file = dir.open_with(
        name,
        OpenOptions::new()
            .read(true)
            .follow(FollowSymlinks::No)
            .nonblock(true),
    )?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    Ok(file)
}

// The owner selects the ambient parent. Do not follow a symlink at the selected root.
pub(crate) fn open_dir(path: &Path) -> io::Result<Dir> {
    if let Some(name) = path.file_name()
        && let Some(parent) = path.parent()
    {
        return Dir::open_ambient_dir(parent, ambient_authority())?.open_dir_nofollow(name);
    }
    Dir::open_ambient_dir(path, ambient_authority())
}

pub(crate) fn relative_path(path: &str) -> bool {
    path.split('/').all(normal_component)
}

pub(crate) fn normal_component(part: &str) -> bool {
    !part.is_empty() && part != "." && part != ".." && !part.contains(['/', '\0'])
}

pub(crate) fn suggestions(dir: &Dir) -> io::Result<Vec<String>> {
    fn walk(dir: &Dir, prefix: &str, depth: usize, found: &mut Vec<String>) -> io::Result<()> {
        if depth == 0 {
            return Ok(());
        }
        let mut entries = dir.entries()?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            if found.len() == 20 {
                break;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name == ".git" || !entry.file_type()?.is_dir() {
                continue;
            }
            let Ok(child) = dir.open_dir_nofollow(&name) else {
                continue;
            };
            let path = format!("{prefix}{name}");
            if child
                .symlink_metadata(SKILL_FILE)
                .is_ok_and(|info| info.is_file())
            {
                found.push(path.clone());
            }
            if found.len() < 20 {
                walk(&child, &format!("{path}/"), depth - 1, found)?;
            }
        }
        Ok(())
    }

    let mut found = Vec::new();
    walk(dir, "", 4, &mut found)?;
    Ok(found)
}
