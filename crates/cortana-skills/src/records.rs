use std::{
    ffi::OsStr,
    fs::{self, File, TryLockError},
    io::{self, BufReader},
    path::{Path, PathBuf},
};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt, OpenOptionsSyncExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, DirBuilder, DirBuilderExt, OpenOptions, OpenOptionsExt},
};
use cortana_core::BoxError;
use serde::{Deserialize, Serialize};

use crate::{
    EnableResult, FileStatus, SkillList, SkillRecord,
    frontmatter::valid_name,
    tree::{Tree, open_dir, open_regular},
};

const VERSION: u32 = 1;
const STAGING: &str = ".staging";
const PREVIOUS: &str = "previous";

pub(crate) struct Store {
    pub(crate) path: PathBuf,
    /// Absolute records file path with a canonical parent.
    pub(crate) records_path: PathBuf,
}

pub(crate) struct Stage {
    pub(crate) dir: Dir,
    pub(crate) path: PathBuf,
    parent: Dir,
    name: String,
    _lease: DirectoryLock,
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = self.parent.remove_dir_all(&self.name);
    }
}

#[derive(Serialize, Deserialize)]
struct Records {
    version: u32,
    skills: Vec<SkillRecord>,
}

struct PendingRecords {
    dir: Dir,
    name: String,
}

impl Drop for PendingRecords {
    fn drop(&mut self) {
        let _ = self.dir.remove_file(&self.name);
    }
}

impl Store {
    pub(crate) fn open(dir: &Path, records: &Path) -> Result<Self, BoxError> {
        let records = std::path::absolute(records)?;
        let records_file = records.file_name().ok_or("skill 记录需要文件名")?;
        let records_dir = records.parent().expect("absolute file has a parent");
        fs::create_dir_all(records_dir)?;
        fs::create_dir_all(dir)?;
        let root = open_dir(&std::path::absolute(dir)?)?;
        match root.create_dir_with(STAGING, DirBuilder::new().mode(0o700)) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error.into()),
        }
        Self::clean_stages(&root)?;
        Ok(Self {
            path: dir.canonicalize()?,
            records_path: records_dir.canonicalize()?.join(records_file),
        })
    }

    fn clean_stages(root: &Dir) -> io::Result<()> {
        let parent = root.open_dir_nofollow(STAGING)?;
        let _lock = lock(&parent)?;
        for entry in parent.entries()? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let dir = match parent.open_dir_nofollow(&name) {
                Ok(dir) => dir,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let lease = dir.into_std_file();
            match lease.try_lock() {
                Ok(()) => match parent.remove_dir_all(&name) {
                    Ok(()) => (),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    Err(error) => return Err(error),
                },
                Err(TryLockError::WouldBlock) => (),
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
        Ok(())
    }

    pub(crate) fn stage(&self) -> io::Result<Stage> {
        let parent = self.root()?.open_dir_nofollow(STAGING)?;
        let _lock = lock(&parent)?;
        let name = random_name();
        parent.create_dir_with(&name, DirBuilder::new().mode(0o700))?;
        let opened = parent.open_dir_nofollow(&name).and_then(|dir| {
            let lease = lock(&dir)?;
            Ok((dir, lease))
        });
        let (dir, lease) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                let _ = parent.remove_dir_all(&name);
                return Err(error);
            }
        };
        Ok(Stage {
            dir,
            path: self.path.join(STAGING).join(&name),
            parent,
            name,
            _lease: lease,
        })
    }

    fn root(&self) -> io::Result<Dir> {
        open_dir(&self.path)
    }

    fn records_dir(&self) -> io::Result<Dir> {
        let dir = self
            .records_path
            .parent()
            .expect("record file has a parent");
        Dir::open_ambient_dir(dir, ambient_authority())
    }

    fn records_file(&self) -> &OsStr {
        self.records_path
            .file_name()
            .expect("record path has a filename")
    }

    fn records_lock(&self) -> io::Result<File> {
        let mut name = self.records_file().to_os_string();
        name.push(".lock");
        let file = self.records_dir()?.open_with(
            name,
            OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .follow(FollowSymlinks::No)
                .nonblock(true),
        )?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other(
                "expected a regular skills record lock file",
            ));
        }
        let file = file.into_std();
        file.lock()?;
        Ok(file)
    }

    pub(crate) fn load(&self) -> Result<Vec<SkillRecord>, BoxError> {
        let dir = self.records_dir()?;
        let file = match open_regular(&dir, self.records_file()) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("无法读取 skills.json：{error}").into()),
        };
        let Records {
            version,
            mut skills,
        } = serde_json::from_reader(BufReader::new(file))
            .map_err(|error| format!("skills.json 无法解析：{error}"))?;
        if version != VERSION {
            return Err(format!("不支持 skills.json 的版本 {version}").into());
        }
        skills.sort_by(|left, right| left.name.cmp(&right.name));
        if skills.iter().any(|record| !valid_name(&record.name))
            || skills.windows(2).any(|pair| pair[0].name == pair[1].name)
        {
            return Err("skills.json 包含无效或重复的 skill 名字".into());
        }
        Ok(skills)
    }

    fn prepare_records(&self, skills: Vec<SkillRecord>) -> Result<PendingRecords, BoxError> {
        let dir = self.records_dir()?;
        let name = format!(".skills-{}.tmp", random_name());
        let mut file = dir.open_with(
            &name,
            OpenOptions::new().write(true).create_new(true).mode(0o600),
        )?;
        let pending = PendingRecords { dir, name };
        serde_json::to_writer(
            &mut file,
            &Records {
                version: VERSION,
                skills,
            },
        )?;
        file.sync_all()?;
        Ok(pending)
    }

    fn write_records(&self, pending: &PendingRecords) -> io::Result<()> {
        pending
            .dir
            .rename(&pending.name, &pending.dir, self.records_file())
    }

    pub(crate) fn snapshot(&self, name: &str) -> Result<Tree, BoxError> {
        Tree::read(&self.root()?.open_dir_nofollow(name)?, false)
    }

    fn file_status(root: &Dir, record: &SkillRecord) -> FileStatus {
        match root.open_dir_nofollow(&record.name) {
            Ok(dir) if Tree::read(&dir, false).is_ok_and(|tree| tree.digest() == record.digest) => {
                FileStatus::Matched
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => FileStatus::Missing,
            _ => FileStatus::Changed,
        }
    }

    pub(crate) fn list(&self) -> Result<SkillList, BoxError> {
        let records = self.load()?;
        let root = match self.root() {
            Ok(root) => root,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(SkillList {
                    installed: records
                        .into_iter()
                        .map(|record| (record, FileStatus::Missing))
                        .collect(),
                    unrecorded: Vec::new(),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let mut unrecorded = Vec::new();
        for entry in root.entries()? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if !name.starts_with('.')
                && entry.file_type()?.is_dir()
                && records
                    .binary_search_by(|record| record.name.cmp(&name))
                    .is_err()
            {
                unrecorded.push(name);
            }
        }
        unrecorded.sort();
        let installed = records
            .into_iter()
            .map(|record| {
                let status = Self::file_status(&root, &record);
                (record, status)
            })
            .collect();
        Ok(SkillList {
            installed,
            unrecorded,
        })
    }

    pub(crate) fn publish(&self, stage: &Stage, record: &SkillRecord) -> Result<(), BoxError> {
        if Tree::read(&stage.dir.open_dir_nofollow("skill")?, false)?.digest() != record.digest {
            return Err("skill 暂存内容在检查期间发生变化，请重新安装".into());
        }
        let root = self.root()?;
        let _lock = lock(&root.open_dir_nofollow(STAGING)?)?;
        let _records = self.records_lock()?;
        let mut records = self.load()?;
        match records.binary_search_by(|other| other.name.cmp(&record.name)) {
            Ok(index) => records[index] = record.clone(),
            Err(index) => records.insert(index, record.clone()),
        }
        let pending = self.prepare_records(records)?;
        let backed_up = move_aside(&root, &record.name, stage)?;
        let swapped = stage
            .dir
            .rename("skill", &root, &record.name)
            .and_then(|()| {
                if let Err(error) = self.write_records(&pending) {
                    root.rename(&record.name, &stage.dir, "skill")?;
                    return Err(error);
                }
                Ok(())
            });
        if swapped.is_err() && backed_up {
            stage.dir.rename(PREVIOUS, &root, &record.name)?;
        }
        swapped?;
        Ok(())
    }

    pub(crate) fn enable(&self, name: &str) -> Result<EnableResult, BoxError> {
        let root = self.root()?;
        let _lock = lock(&root.open_dir_nofollow(STAGING)?)?;
        let _records = self.records_lock()?;
        let mut records = self.load()?;
        let Some(record) = records.iter_mut().find(|record| record.name == name) else {
            return Ok(EnableResult::Unknown);
        };
        if Self::file_status(&root, record) != FileStatus::Matched {
            return Ok(EnableResult::ReinstallRequired);
        }
        if record.enabled {
            return Ok(EnableResult::AlreadyEnabled);
        }
        record.enabled = true;
        record.owner_enabled = true;
        self.write_records(&self.prepare_records(records)?)?;
        Ok(EnableResult::Enabled)
    }

    pub(crate) fn remove(&self, name: &str) -> Result<bool, BoxError> {
        let stage = self.stage()?;
        let root = self.root()?;
        let _lock = lock(&root.open_dir_nofollow(STAGING)?)?;
        let _records = self.records_lock()?;
        let mut records = self.load()?;
        let Some(index) = records.iter().position(|record| record.name == name) else {
            // Match the actual spelling on case-insensitive filesystems.
            for entry in root.entries()? {
                let entry = entry?;
                if entry.file_name() == name && entry.file_type()?.is_dir() {
                    return Ok(move_aside(&root, name, &stage)?);
                }
            }
            return Ok(false);
        };
        records.remove(index);
        let pending = self.prepare_records(records)?;
        let backed_up = move_aside(&root, name, &stage)?;
        if let Err(error) = self.write_records(&pending) {
            if backed_up {
                stage.dir.rename(PREVIOUS, &root, name)?;
            }
            return Err(error.into());
        }
        Ok(true)
    }
}

struct DirectoryLock(File);

impl Drop for DirectoryLock {
    fn drop(&mut self) {
        // A cloned descriptor shares the lock with the original directory handle.
        let _ = self.0.unlock();
    }
}

fn lock(dir: &Dir) -> io::Result<DirectoryLock> {
    let file = dir.try_clone()?.into_std_file();
    file.lock()?;
    Ok(DirectoryLock(file))
}

fn move_aside(root: &Dir, name: &str, stage: &Stage) -> io::Result<bool> {
    match root.rename(name, &stage.dir, PREVIOUS) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn random_name() -> String {
    format!("{:032x}", rand::random::<u128>())
}
