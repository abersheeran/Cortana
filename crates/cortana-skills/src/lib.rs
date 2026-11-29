//! Owner-installed Agent Skills, with review before activation and verified file reads.
#![warn(missing_docs)]

mod access;
mod frontmatter;
mod records;
mod review;
mod source;
mod tree;

use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use cap_fs_ext::DirExt;
use cortana_core::{BoxError, Hook, Model, ToolSource};
use serde::{Deserialize, Serialize};
use tokio::{sync::Mutex, task};

use records::{Stage, Store};
use source::Source;
use tree::{SKILL_FILE, Tree, normal_component, open_dir, suggestions};

/// Paths supplied by the application. The crate reads no configuration or environment variables.
pub struct SkillsConfig {
    /// Directory containing installed skills and a hidden staging area.
    pub dir: PathBuf,
    /// Versioned JSON file containing the owner's installation records.
    pub records: PathBuf,
    /// Git program used for HTTPS sources.
    pub git: PathBuf,
}

/// A cheap-to-clone skill manager and owner command API.
#[derive(Clone)]
pub struct Skills {
    store: Arc<Store>,
    git: PathBuf,
    reviewer: Arc<dyn Model>,
    mutations: Arc<Mutex<()>>,
}

/// A risk found by model review or by a deterministic file check.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Finding {
    /// Skill-relative file path reported by the check.
    pub file: String,
    /// One-based line number, if applicable.
    pub line: Option<usize>,
    /// Short risk label.
    pub risk: String,
    /// Explanation for the owner.
    pub detail: String,
}

/// The result of reviewing a staged skill.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Review {
    /// The checks found no risks.
    Passed,
    /// The checks found possible risks.
    Flagged {
        /// Findings from the completed checks.
        findings: Vec<Finding>,
    },
    /// The review could not complete.
    Failed {
        /// Reason the review stopped.
        error: String,
        /// Findings from checks that completed before the failure.
        findings: Vec<Finding>,
    },
}

/// The review and content identity saved for one installed skill.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct SkillRecord {
    /// Validated frontmatter name and installed directory name.
    pub name: String,
    /// Normalized frontmatter description from the reviewed content.
    pub description: String,
    /// Absolute local source path or normalized HTTPS Git URL.
    pub source: String,
    /// Explicit Git branch, tag, or commit used to fetch the source.
    pub git_ref: Option<String>,
    /// Selected directory relative to the repository root.
    pub subpath: Option<String>,
    /// Resolved checkout commit for a Git install.
    pub commit: Option<String>,
    /// Installation time in Unix seconds.
    pub installed_at: u64,
    /// Hex-encoded SHA-256 digest of paths, executable bits, lengths, and contents.
    pub digest: String,
    /// Result of the installation review.
    pub review: Review,
    /// Whether the skill is enabled for Cortana.
    pub enabled: bool,
    /// Whether the owner enabled a skill whose review did not pass.
    pub owner_enabled: bool,
}

/// A completed installation, including files the text reviewer could not read.
#[derive(Debug)]
pub struct InstallReport {
    /// Published installation record.
    pub record: SkillRecord,
    /// Relative paths of other binary files, which do not by themselves flag the skill.
    pub unreviewed: Vec<String>,
}

/// Whether the installed directory still matches its record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileStatus {
    /// The directory and digest match.
    Matched,
    /// The directory cannot be verified against the digest.
    Changed,
    /// The installed directory is missing.
    Missing,
}

/// The owner's skill inventory, in name order.
#[derive(Debug)]
pub struct SkillList {
    /// Recorded skills with their current file status.
    pub installed: Vec<(SkillRecord, FileStatus)>,
    /// Directories with no installation record, which Cortana does not load.
    pub unrecorded: Vec<String>,
}

/// Result of an owner command to enable a skill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnableResult {
    /// The owner enabled the skill.
    Enabled,
    /// The skill was already enabled and its files match.
    AlreadyEnabled,
    /// No record has this name.
    Unknown,
    /// The directory is missing or differs from the installation.
    ReinstallRequired,
}

impl Skills {
    /// Open the installation store, creating its directories and clearing abandoned stages.
    pub fn open(config: SkillsConfig, reviewer: Arc<dyn Model>) -> Result<Self, BoxError> {
        Ok(Self {
            store: Arc::new(Store::open(&config.dir, &config.records)?),
            git: config.git,
            reviewer,
            mutations: Arc::default(),
        })
    }

    /// Directory containing installed skills and their staging area.
    pub fn dir(&self) -> &Path {
        &self.store.path
    }

    /// File containing the owner's skill installation records.
    pub fn records_path(&self) -> &Path {
        &self.store.records_path
    }

    /// Append the enabled catalog at the start of each model step.
    pub fn hook(&self) -> Arc<dyn Hook> {
        Arc::new(access::Access(self.store.clone()))
    }

    /// Supply the read-only skill tool on steps with an enabled skill.
    pub fn tool_source(&self) -> Arc<dyn ToolSource> {
        Arc::new(access::Access(self.store.clone()))
    }

    /// Stage, review, and install a skill on behalf of the owner.
    ///
    /// Local sources use absolute paths or `~/` with the home supplied by the app.
    /// Git sources use HTTPS and can select a directory inside the checkout.
    /// Flagged and incomplete reviews still publish a record, with the skill disabled.
    pub async fn install(
        &self,
        source: &str,
        subpath: Option<&str>,
        home: Option<&Path>,
    ) -> Result<InstallReport, BoxError> {
        let source = Source::parse(source, subpath, home)?;
        let guard = self.mutations.clone().lock_owned().await;
        let store = self.store.clone();
        let stage = task::spawn_blocking(move || store.stage()).await??;
        let commit = match &source {
            Source::Local(_) => None,
            Source::Git(repo) => {
                stage.dir.create_dir("checkout")?;
                Some(repo.fetch(&self.git, &stage.path.join("checkout")).await?)
            }
        };
        let Prepared {
            stage,
            tree,
            name,
            description,
            source,
            git_ref,
            subpath,
        } = task::spawn_blocking(move || prepare(stage, source)).await??;
        let digest = tree.digest();
        let (review, unreviewed) = review::check(
            &*self.reviewer,
            &tree,
            &name,
            &description,
            &source,
            git_ref.as_deref(),
            subpath.as_deref(),
        )
        .await;
        let record = SkillRecord {
            name,
            description,
            source,
            git_ref,
            subpath,
            commit,
            installed_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            digest,
            enabled: review == Review::Passed,
            owner_enabled: false,
            review,
        };
        let store = self.store.clone();
        task::spawn_blocking(move || {
            let _guard = guard;
            store.publish(&stage, &record)?;
            Ok(InstallReport { record, unreviewed })
        })
        .await?
    }

    /// Check the files of each recorded skill and find unrecorded directories.
    pub async fn list(&self) -> Result<SkillList, BoxError> {
        let store = self.store.clone();
        task::spawn_blocking(move || store.list()).await?
    }

    /// Enable a recorded skill after verifying the installed files against its digest.
    pub async fn enable(&self, name: &str) -> Result<EnableResult, BoxError> {
        let guard = self.mutations.clone().lock_owned().await;
        let store = self.store.clone();
        let name = name.to_owned();
        task::spawn_blocking(move || {
            let _guard = guard;
            store.enable(&name)
        })
        .await?
    }

    /// Remove a record and its directory, or an unrecorded non-hidden directory.
    ///
    /// Returns whether there was anything to remove.
    pub async fn remove(&self, name: &str) -> Result<bool, BoxError> {
        if !normal_component(name) || name.starts_with('.') {
            return Err("skill 名字必须是单个非隐藏的目录名".into());
        }
        let guard = self.mutations.clone().lock_owned().await;
        let store = self.store.clone();
        let name = name.to_owned();
        task::spawn_blocking(move || {
            let _guard = guard;
            store.remove(&name)
        })
        .await?
    }
}

struct Prepared {
    stage: Stage,
    tree: Tree,
    name: String,
    description: String,
    source: String,
    git_ref: Option<String>,
    subpath: Option<String>,
}

fn prepare(stage: Stage, source: Source) -> Result<Prepared, BoxError> {
    let (dir, origin, git_ref, subpath) = match source {
        Source::Local(path) => (
            open_dir(&path).map_err(|error| format!("无法打开本机目录 {path:?}：{error}"))?,
            path.canonicalize()?.display().to_string(),
            None,
            None,
        ),
        Source::Git(repo) => (
            repo.selected_dir(&stage.path.join("checkout"))?,
            repo.url,
            repo.git_ref,
            repo.subpath,
        ),
    };
    match dir.symlink_metadata(SKILL_FILE) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let found = suggestions(&dir)?;
            let suggestion = if found.is_empty() {
                String::new()
            } else {
                format!(
                    "。找到含 SKILL.md 的相对目录：{}",
                    found
                        .iter()
                        .map(|path| format!("{path:?}"))
                        .collect::<Vec<_>>()
                        .join("、")
                )
            };
            return Err(format!("指定目录没有 SKILL.md{suggestion}").into());
        }
        result => {
            result?;
        }
    }
    let tree = Tree::read(&dir, true)?;
    let content = tree
        .file(SKILL_FILE)
        .and_then(tree::SkillFile::text)
        .ok_or("SKILL.md 必须是普通 UTF-8 文本文件")?;
    let (name, description) = frontmatter::parse(content)?;
    stage.dir.create_dir("skill")?;
    tree.copy_to(&stage.dir.open_dir_nofollow("skill")?)?;
    Ok(Prepared {
        stage,
        tree,
        name,
        description,
        source: origin,
        git_ref,
        subpath,
    })
}

#[cfg(test)]
mod tests;
