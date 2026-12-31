//! Safe, filtered source staging and `.gitignore` + SHA-256 manifest builder.
//!
//! LayerFS v2.0.1 `project init` imports every entry in a folder and ignores `.gitignore`,
//! while refusing sockets and device nodes. Staging filters out credentials, Cortana internal
//! files, escaping symlinks, special files, and (by default) `.gitignore`-matched artifacts
//! before `project init` runs.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::Command,
};

use regex::Regex;
use sha2::{Digest, Sha256};

use crate::policy::{LocalPaths, PathClass, hidden_path, same, under};

use super::{
    cli::LayerfsError,
    store::{EntryKind, ManifestEntry},
};

const MAX_EXCLUDED_SAMPLES: usize = 20;

/// Minimal safe local `.git/config` (no remotes, no credentials, no hooks, no reflogs, no GPG).
const SAFE_GIT_CONFIG: &str = "\
[core]
\trepositoryformatversion = 0
\tfilemode = true
\tbare = false
\tlogallrefupdates = false
\tautocrlf = false
\thooksPath = /dev/null
[commit]
\tgpgsign = false
[tag]
\tgpgsign = false
";

/// Exact-match broad system / shared directories that must never be auto-imported as a project root.
const BROAD_EXACT_DIRS: &[&str] = &[
    "/Users",
    "/home",
    "/var",
    "/tmp",
    "/private",
    "/private/tmp",
    "/private/var",
    "/opt",
    "/Volumes",
    "/Applications",
];

/// System directories whose entire subtrees must never be imported as a project root.
const BROAD_SUBTREE_DIRS: &[&str] = &["/System", "/Library", "/usr", "/bin", "/sbin", "/etc"];

/// Broad personal top-level folders directly under `$HOME` (exact match; projects *inside*
/// e.g. `$HOME/Documents/GitHub/repo` remain allowed).
const BROAD_HOME_EXACT_CHILDREN: &[&str] = &[
    "Desktop",
    "Documents",
    "Downloads",
    "Pictures",
    "Movies",
    "Music",
    "Public",
    "Applications",
];

/// Summary produced by [`stage_source`].
#[derive(Debug)]
pub(crate) struct StagedProject {
    /// Working-tree digest manifest (excludes `.git/**`).
    pub(crate) manifest: BTreeMap<String, ManifestEntry>,
    /// Number of working-tree files/symlinks imported.
    pub(crate) imported_files: usize,
    /// Total entries excluded during staging.
    pub(crate) excluded_count: usize,
    /// Up to 20 sample excluded entries (`"path (reason)"`).
    pub(crate) excluded_samples: Vec<String>,
}

/// One parsed `.gitignore` pattern scoped to a relative directory prefix.
#[derive(Clone, Debug)]
struct IgnoreRule {
    /// Relative directory prefix where the `.gitignore` lives (`""` for root).
    base: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
    regex: Regex,
}

/// Lightweight `.gitignore`-compatible matcher scoped to a repository tree.
#[derive(Clone, Debug, Default)]
pub(crate) struct IgnoreMatcher {
    rules: Vec<IgnoreRule>,
}

impl IgnoreMatcher {
    /// Load `.git/info/exclude` and root `.gitignore` from `root` if present.
    pub(crate) fn from_root(root: &Path) -> Self {
        let mut matcher = Self::default();
        matcher.load_file("", &root.join(".git/info/exclude"));
        matcher.load_file("", &root.join(".gitignore"));
        matcher
    }

    /// Load a nested `.gitignore` file located at relative directory `rel_dir`.
    pub(crate) fn load_dir(&mut self, root: &Path, rel_dir: &str) {
        if rel_dir.is_empty() {
            return;
        }
        let path = root.join(rel_dir).join(".gitignore");
        self.load_file(rel_dir, &path);
    }

    /// Parse rules from one ignore file if it is a regular readable UTF-8 file.
    pub(crate) fn load_file(&mut self, base: &str, path: &Path) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        if !meta.file_type().is_file() {
            return;
        }
        let Ok(text) = fs::read_to_string(path) else {
            return;
        };
        self.add_rules(base, &text);
    }

    /// Parse `.gitignore` rule lines anchored under relative directory `base`.
    pub(crate) fn add_rules(&mut self, base: &str, text: &str) {
        let base = base.trim_matches('/').to_owned();
        for raw_line in text.lines() {
            let line = raw_line.trim_end_matches('\r');
            if line.is_empty() {
                continue;
            }
            // Unescaped leading `#` is a comment.
            if line.starts_with('#') {
                continue;
            }
            let line = trim_unescaped_trailing_spaces(line);
            if line.is_empty() {
                continue;
            }
            let (negated, rest) = if let Some(stripped) = line.strip_prefix('!') {
                (true, stripped)
            } else if let Some(stripped) = line.strip_prefix("\\!") {
                (false, stripped)
            } else if let Some(stripped) = line.strip_prefix("\\#") {
                (false, stripped)
            } else {
                (false, line)
            };
            if rest.is_empty() {
                continue;
            }
            let (dir_only, pat) = match rest.strip_suffix('/') {
                Some(stripped) => (true, stripped),
                None => (false, rest),
            };
            if pat.is_empty() {
                continue;
            }
            let (anchored, pat) = match pat.strip_prefix('/') {
                Some(stripped) => (true, stripped),
                None => (pat.contains('/'), pat),
            };
            if let Ok(regex) = compile_gitignore_glob(pat, anchored) {
                self.rules.push(IgnoreRule {
                    base: base.clone(),
                    negated,
                    dir_only,
                    anchored,
                    regex,
                });
            }
        }
    }

    /// Whether `rel_path` (POSIX-style relative path without leading `/`) is ignored.
    pub(crate) fn is_ignored(&self, rel_path: &str, is_dir: bool) -> bool {
        let rel_path = rel_path.trim_matches('/');
        if rel_path.is_empty() {
            return false;
        }
        // Check ancestor directories first when testing a file (a parent ignored dir ignores children).
        if !is_dir {
            let mut prefix = String::new();
            let mut parts = rel_path.split('/').peekable();
            while let Some(part) = parts.next() {
                if parts.peek().is_none() {
                    break;
                }
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(part);
                if self.matches_direct(&prefix, true) {
                    return true;
                }
            }
        }
        self.matches_direct(rel_path, is_dir)
    }

    fn matches_direct(&self, rel_path: &str, is_dir: bool) -> bool {
        let mut ignored = false;
        for rule in &self.rules {
            if rule.dir_only && !is_dir {
                continue;
            }
            let scoped = if rule.base.is_empty() {
                rel_path
            } else if let Some(rest) = rel_path
                .strip_prefix(&rule.base)
                .and_then(|s| s.strip_prefix('/'))
            {
                rest
            } else {
                continue;
            };
            let target = if rule.anchored {
                scoped
            } else {
                scoped.rsplit('/').next().unwrap_or(scoped)
            };
            if rule.regex.is_match(target) {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

/// Stage a safely filtered copy of `source_root` into empty directory `staging_dir`.
/// Validate that `source_root` is a safe, specific project directory suitable for LayerFS import.
///
/// Rejects sensitive paths, filesystem roots, broad system/home folders (`$HOME`, `/tmp`,
/// `$HOME/Desktop`, `$HOME/Documents`, `$HOME/Downloads`, `$HOME/Library`, etc.), and any
/// directory overlapping or enclosing LayerFS/Cortana internal roots.
pub(crate) fn validate_import_source(
    source_root: &Path,
    paths: &LocalPaths,
    excluded_roots: &[PathBuf],
) -> Result<PathBuf, LayerfsError> {
    if hidden_path(source_root) {
        return Err(LayerfsError::Invalid(
            "源目录路径包含不可见控制字符，已拒绝导入。".into(),
        ));
    }
    let canonical = fs::canonicalize(source_root).map_err(|err| {
        LayerfsError::Invalid(format!(
            "源目录不可访问（{}）：{err}",
            source_root.display()
        ))
    })?;
    if !canonical.is_dir() {
        return Err(LayerfsError::Invalid(format!(
            "源路径不是目录：{}",
            source_root.display()
        )));
    }
    if paths.classify(source_root, &canonical) != PathClass::Normal
        || paths.forbidden_child_path(source_root, false)
        || paths.forbidden_child_path(&canonical, false)
    {
        return Err(LayerfsError::Invalid(format!(
            "源目录位于受保护或敏感位置，拒绝导入 LayerFS：{}",
            source_root.display()
        )));
    }
    if canonical.parent().is_none() {
        return Err(LayerfsError::Invalid(
            "源目录不能是文件系统根目录，拒绝自动导入 LayerFS。".into(),
        ));
    }

    for dir in BROAD_EXACT_DIRS {
        let p = Path::new(dir);
        let resolved = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        if same(&canonical, p) || same(&canonical, &resolved) {
            return Err(LayerfsError::Invalid(format!(
                "源目录范围过大（{}），拒绝自动导入 LayerFS；请指定具体的项目根目录。",
                source_root.display()
            )));
        }
    }
    for dir in BROAD_SUBTREE_DIRS {
        let p = Path::new(dir);
        let resolved = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        if under(&canonical, p) || under(&canonical, &resolved) {
            return Err(LayerfsError::Invalid(format!(
                "源目录位于系统目录（{}），拒绝自动导入 LayerFS；请指定具体的项目根目录。",
                source_root.display()
            )));
        }
    }

    let mut home_candidates: Vec<PathBuf> = Vec::new();
    if let Some(h) = &paths.home {
        home_candidates.push(h.clone());
    }
    if let Some(env_home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        home_candidates.push(PathBuf::from(env_home));
    }
    for raw_home in home_candidates {
        let home = fs::canonicalize(&raw_home).unwrap_or(raw_home);
        if same(&canonical, &home) {
            return Err(LayerfsError::Invalid(format!(
                "源目录是用户主目录 HOME（{}），拒绝整目录自动导入 LayerFS；请指定具体的项目根目录。",
                source_root.display()
            )));
        }
        let home_lib = home.join("Library");
        let home_lib_resolved = fs::canonicalize(&home_lib).unwrap_or_else(|_| home_lib.clone());
        if under(&canonical, &home_lib) || under(&canonical, &home_lib_resolved) {
            return Err(LayerfsError::Invalid(format!(
                "源目录位于用户 Library 目录（{}），拒绝自动导入 LayerFS。",
                source_root.display()
            )));
        }
        for child in BROAD_HOME_EXACT_CHILDREN {
            let folder = home.join(child);
            let folder_resolved = fs::canonicalize(&folder).unwrap_or_else(|_| folder.clone());
            if same(&canonical, &folder) || same(&canonical, &folder_resolved) {
                return Err(LayerfsError::Invalid(format!(
                    "源目录是范围过大的个人根目录（{}），拒绝整目录自动导入 LayerFS；请指定其中的具体项目目录。",
                    source_root.display()
                )));
            }
        }
    }

    for root in excluded_roots {
        let resolved_root = fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        if under(&canonical, root) || under(&canonical, &resolved_root) {
            return Err(LayerfsError::Invalid(format!(
                "源目录位于 LayerFS/Cortana 内部或挂载目录内（{}），拒绝导入。",
                source_root.display()
            )));
        }
        if under(root, &canonical) || under(&resolved_root, &canonical) {
            return Err(LayerfsError::Invalid(format!(
                "源目录包含 LayerFS/Cortana 内部数据或挂载目录（{}），范围过大，拒绝自动导入。",
                source_root.display()
            )));
        }
    }

    Ok(canonical)
}

/// Compute the live filtered manifest of `source_root` using the exact same rules as [`stage_source`]
/// without copying files or synthesizing `.git`.
pub(crate) fn scan_source_manifest(
    source_root: &Path,
    paths: &LocalPaths,
    excluded_roots: &[PathBuf],
    include_ignored: bool,
) -> Result<BTreeMap<String, ManifestEntry>, LayerfsError> {
    let canonical = validate_import_source(source_root, paths, excluded_roots)?;
    let mut ignore = IgnoreMatcher::from_root(&canonical);
    let mut state = StageState {
        source_root: &canonical,
        staging_dir: None,
        paths,
        excluded_roots,
        include_ignored,
        manifest: BTreeMap::new(),
        imported_files: 0,
        excluded_count: 0,
        excluded_samples: Vec::new(),
    };
    stage_dir(&canonical, "", &mut ignore, &mut state)?;
    Ok(state.manifest)
}

/// Copy `source_root` into `staging_dir` after enforcing security, `.gitignore`, and special-file rules,
/// and return the working-tree SHA-256 manifest (excluding `.git/**`).
pub(crate) fn stage_source(
    source_root: &Path,
    staging_dir: &Path,
    paths: &LocalPaths,
    excluded_roots: &[PathBuf],
    include_ignored: bool,
) -> Result<StagedProject, LayerfsError> {
    let canonical = validate_import_source(source_root, paths, excluded_roots)?;
    fs::create_dir_all(staging_dir)?;

    let mut ignore = IgnoreMatcher::from_root(&canonical);
    let mut state = StageState {
        source_root: &canonical,
        staging_dir: Some(staging_dir),
        paths,
        excluded_roots,
        include_ignored,
        manifest: BTreeMap::new(),
        imported_files: 0,
        excluded_count: 0,
        excluded_samples: Vec::new(),
    };

    stage_dir(&canonical, "", &mut ignore, &mut state)?;
    synthesize_offline_git(&canonical, staging_dir, &mut state)?;

    Ok(StagedProject {
        manifest: state.manifest,
        imported_files: state.imported_files,
        excluded_count: state.excluded_count,
        excluded_samples: state.excluded_samples,
    })
}

struct StageState<'a> {
    source_root: &'a Path,
    staging_dir: Option<&'a Path>,
    paths: &'a LocalPaths,
    excluded_roots: &'a [PathBuf],
    include_ignored: bool,
    manifest: BTreeMap<String, ManifestEntry>,
    imported_files: usize,
    excluded_count: usize,
    excluded_samples: Vec<String>,
}

impl StageState<'_> {
    fn record_excluded(&mut self, rel: &str, reason: &str) {
        self.excluded_count += 1;
        if self.excluded_samples.len() < MAX_EXCLUDED_SAMPLES {
            self.excluded_samples.push(format!("{rel} ({reason})"));
        }
    }
}

fn stage_dir(
    current_dir: &Path,
    rel_prefix: &str,
    ignore: &mut IgnoreMatcher,
    state: &mut StageState<'_>,
) -> Result<(), LayerfsError> {
    let mut entries: Vec<_> = fs::read_dir(current_dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|e| e.file_name());

    let mut local_ignore = ignore.clone();
    if !rel_prefix.is_empty() {
        local_ignore.load_dir(state.source_root, rel_prefix);
    }

    for entry in entries {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            state.record_excluded(&format!("{rel_prefix}/<non-utf8>"), "非 UTF-8 文件名");
            continue;
        };
        let rel = if rel_prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{rel_prefix}/{name}")
        };
        let src_path = entry.path();

        // Never copy any source `.git` directory/file (root `.git` is synthesized cleanly offline;
        // nested `.git` metadata is skipped completely).
        if name == ".git" || (cfg!(windows) && name.eq_ignore_ascii_case(".git")) {
            if rel != ".git" {
                state.record_excluded(&rel, "跳过嵌套 .git 元数据");
            }
            continue;
        }
        if is_os_noise(name) {
            state.record_excluded(&rel, "系统临时文件");
            continue;
        }
        if hidden_path(&src_path) {
            state.record_excluded(&rel, "路径含不可见控制字符");
            continue;
        }
        if state
            .excluded_roots
            .iter()
            .any(|root| under(&src_path, root))
        {
            state.record_excluded(&rel, "LayerFS 内部或挂载目录");
            continue;
        }

        let meta = fs::symlink_metadata(&src_path)?;
        #[cfg(windows)]
        if std::os::windows::fs::MetadataExt::file_attributes(&meta) & 0x400 != 0 {
            state.record_excluded(&rel, "Windows 重解析点");
            continue;
        }
        let ftype = meta.file_type();

        // Unconditional security classification check before reading/copying anything.
        if is_sensitive_path(state.paths, &src_path) {
            state.record_excluded(&rel, "凭据或受保护路径");
            continue;
        }

        if ftype.is_dir() {
            if !state.include_ignored && local_ignore.is_ignored(&rel, true) {
                state.record_excluded(&rel, ".gitignore 忽略目录");
                continue;
            }
            if let Some(staging_dir) = state.staging_dir {
                let dest_dir = staging_dir.join(&rel);
                fs::create_dir_all(&dest_dir)?;
            }
            stage_dir(&src_path, &rel, &mut local_ignore, state)?;
        } else if ftype.is_file() {
            if !state.include_ignored && local_ignore.is_ignored(&rel, false) {
                state.record_excluded(&rel, ".gitignore 忽略文件");
                continue;
            }
            let sha256 = if let Some(staging_dir) = state.staging_dir {
                let dest_file = staging_dir.join(&rel);
                if let Some(parent) = dest_file.parent() {
                    fs::create_dir_all(parent)?;
                }
                copy_and_hash_file(&src_path, &dest_file, &meta)?
            } else {
                hash_file(&src_path)?
            };
            let mode = file_mode(&meta);
            state.manifest.insert(
                rel,
                ManifestEntry {
                    kind: EntryKind::File,
                    sha256,
                    mode,
                },
            );
            state.imported_files += 1;
        } else if ftype.is_symlink() {
            if !state.include_ignored && local_ignore.is_ignored(&rel, false) {
                state.record_excluded(&rel, ".gitignore 忽略符号链接");
                continue;
            }
            let target = fs::read_link(&src_path)?;
            if !is_safe_relative_symlink(state.source_root, &src_path, &target, state.paths) {
                state.record_excluded(&rel, "越界或敏感符号链接");
                continue;
            }
            if let Some(staging_dir) = state.staging_dir {
                let dest_link = staging_dir.join(&rel);
                if let Some(parent) = dest_link.parent() {
                    fs::create_dir_all(parent)?;
                }
                create_symlink(&target, &dest_link)?;
            }
            let sha256 = hash_bytes(target.to_string_lossy().as_bytes());
            state.manifest.insert(
                rel,
                ManifestEntry {
                    kind: EntryKind::Symlink,
                    sha256,
                    mode: 0o777,
                },
            );
            state.imported_files += 1;
        } else {
            // Unix sockets, FIFOs, block/char devices are refused by `layerfs project init`.
            state.record_excluded(&rel, "特殊文件（socket/FIFO/设备）");
        }
    }
    Ok(())
}

/// Synthesize a clean single-commit offline `.git` repository inside `staging_dir` whenever
/// `source_root/.git` exists (directory or worktree gitfile), without copying any source `.git`
/// objects, history, reflogs, `FETCH_HEAD`, remotes, credentials, or hooks.
fn synthesize_offline_git(
    source_root: &Path,
    staging_dir: &Path,
    state: &mut StageState<'_>,
) -> Result<(), LayerfsError> {
    if fs::symlink_metadata(source_root.join(".git")).is_err() {
        return Ok(());
    }
    state.record_excluded(
        ".git",
        "不导入源 .git 对象/历史/日志/FETCH_HEAD/凭据，改建干净离线基线仓库",
    );

    run_clean_git(
        staging_dir,
        &["-c", "init.defaultBranch=main", "init", "-q", "--template="],
    )?;

    let dest_git = staging_dir.join(".git");
    let _ = fs::remove_dir_all(dest_git.join("hooks"));
    let _ = fs::remove_dir_all(dest_git.join("logs"));
    fs::write(dest_git.join("config"), SAFE_GIT_CONFIG)?;

    // Only already-filtered files exist in `staging_dir`; `-f` ensures force-tracked files matching
    // `.gitignore` also start clean in `git status` while new ignored files remain ignored later.
    run_clean_git(
        staging_dir,
        &[
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.hooksPath=/dev/null",
            "add",
            "-A",
            "-f",
        ],
    )?;
    run_clean_git(
        staging_dir,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.logAllRefUpdates=false",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            "user.name=Cortana",
            "-c",
            "user.email=cortana@local",
            "commit",
            "-q",
            "--allow-empty",
            "--no-verify",
            "--no-gpg-sign",
            "-m",
            "LayerFS workspace baseline",
        ],
    )?;

    // Strip any incidental logs or commit message scratch files.
    let _ = fs::remove_dir_all(dest_git.join("logs"));
    let _ = fs::remove_file(dest_git.join("COMMIT_EDITMSG"));
    Ok(())
}

fn run_clean_git(dir: &Path, args: &[&str]) -> Result<(), LayerfsError> {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Cortana")
        .env("GIT_AUTHOR_EMAIL", "cortana@local")
        .env("GIT_COMMITTER_NAME", "Cortana")
        .env("GIT_COMMITTER_EMAIL", "cortana@local");
    for var in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_COMMON_DIR",
        "GIT_NAMESPACE",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
    ] {
        cmd.env_remove(var);
    }
    let output = cmd.output().map_err(|err| {
        LayerfsError::Invalid(format!(
            "在工作区暂存目录初始化干净离线 .git 基线失败（无法执行 git）：{err}"
        ))
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(LayerfsError::Invalid(format!(
            "初始化干净离线 .git 基线失败（git {}）：{}",
            args.join(" "),
            stderr.trim()
        )));
    }
    Ok(())
}

/// Check whether `path` is classified as sensitive, credential, config, persistence, or Cortana data.
pub(crate) fn is_sensitive_path(paths: &LocalPaths, path: &Path) -> bool {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    paths.classify(path, &resolved) != PathClass::Normal
        || paths.forbidden_child_path(path, false)
        || paths.forbidden_child_path(&resolved, false)
}

/// Validate that a symlink target is relative, stays inside `root`, and is not sensitive.
pub(crate) fn is_safe_relative_symlink(
    root: &Path,
    link_path: &Path,
    target: &Path,
    paths: &LocalPaths,
) -> bool {
    if target.is_absolute() || hidden_path(target) {
        return false;
    }
    let Some(parent) = link_path.parent() else {
        return false;
    };
    let joined = normalize_lexical(&parent.join(target));
    if !under(&joined, root) {
        return false;
    }
    if is_sensitive_path(paths, &joined) {
        return false;
    }
    // If the target exists on disk, ensure its canonical resolution also stays inside `root`.
    if let Ok(resolved) = fs::canonicalize(&joined)
        && (!under(&resolved, root) || is_sensitive_path(paths, &resolved))
    {
        return false;
    }
    true
}

/// Inspect a path on disk into a [`ManifestEntry`] (or `None` if absent).
pub(crate) fn inspect_manifest_entry(path: &Path) -> Result<Option<ManifestEntry>, LayerfsError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(LayerfsError::Io(err)),
    };
    let ftype = meta.file_type();
    if ftype.is_file() {
        Ok(Some(ManifestEntry {
            kind: EntryKind::File,
            sha256: hash_file(path)?,
            mode: file_mode(&meta),
        }))
    } else if ftype.is_symlink() {
        let target = fs::read_link(path)?;
        Ok(Some(ManifestEntry {
            kind: EntryKind::Symlink,
            sha256: hash_bytes(target.to_string_lossy().as_bytes()),
            mode: 0o777,
        }))
    } else {
        Err(LayerfsError::Invalid(format!(
            "目标路径不是普通文件或符号链接：{}",
            path.display()
        )))
    }
}

/// Compute lowercase hex SHA-256 of a file.
pub(crate) fn hash_file(path: &Path) -> Result<String, LayerfsError> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

/// Compute lowercase hex SHA-256 of raw bytes.
pub(crate) fn hash_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_lower(&hasher.finalize())
}

fn copy_and_hash_file(
    src: &Path,
    dest: &Path,
    meta: &fs::Metadata,
) -> Result<String, LayerfsError> {
    let mut reader = File::open(src)?;
    let mut writer = File::create(dest)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        io::Write::write_all(&mut writer, &buf[..n])?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(meta.permissions().mode() & 0o7777);
        fs::set_permissions(dest, perms)?;
    }
    #[cfg(not(unix))]
    let _ = meta;
    Ok(hex_lower(&hasher.finalize()))
}

/// Read POSIX permission bits (default `0o644` on non-Unix).
pub(crate) fn file_mode(meta: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o7777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0o644
    }
}

/// Create a symlink at `dest` pointing to `target`.
pub(crate) fn create_symlink(target: &Path, dest: &Path) -> Result<(), LayerfsError> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, dest)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (target, dest);
        Err(LayerfsError::UnsupportedPlatform)
    }
}

fn is_os_noise(name: &str) -> bool {
    matches!(name, ".DS_Store" | "Thumbs.db")
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn trim_unescaped_trailing_spaces(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        if end >= 2 && bytes[end - 2] == b'\\' {
            break;
        }
        end -= 1;
    }
    &line[..end]
}

fn compile_gitignore_glob(pattern: &str, _anchored: bool) -> Result<Regex, regex::Error> {
    let mut out = String::from("^");
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' if i + 1 < chars.len() => {
                out.push_str(&regex::escape(&chars[i + 1].to_string()));
                i += 2;
            }
            '*' if i + 1 < chars.len() && chars[i + 1] == '*' => {
                if i + 2 < chars.len() && chars[i + 2] == '/' {
                    out.push_str("(?:.*/)?");
                    i += 3;
                } else {
                    out.push_str(".*");
                    i += 2;
                }
            }
            '*' => {
                out.push_str("[^/]*");
                i += 1;
            }
            '?' => {
                out.push_str("[^/]");
                i += 1;
            }
            '[' => {
                let mut j = i + 1;
                if j < chars.len() && matches!(chars[j], '!' | '^') {
                    j += 1;
                }
                while j < chars.len() && chars[j] != ']' {
                    j += 1;
                }
                if j < chars.len() {
                    out.push('[');
                    let start = i + 1;
                    if chars[start] == '!' {
                        out.push('^');
                        for ch in &chars[start + 1..j] {
                            out.push(*ch);
                        }
                    } else {
                        for ch in &chars[start..j] {
                            out.push(*ch);
                        }
                    }
                    out.push(']');
                    i = j + 1;
                } else {
                    out.push_str("\\[");
                    i += 1;
                }
            }
            ch => {
                out.push_str(&regex::escape(&ch.to_string()));
                i += 1;
            }
        }
    }
    out.push('$');
    Regex::new(&out)
}
