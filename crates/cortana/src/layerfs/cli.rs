//! Thin async CLI adapter for LayerFS v2.0.1 (`--json --detail --caller`).

#[cfg(windows)]
mod windows;

use std::{
    fmt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{process::Command, time::timeout};

/// Short timeout for version/availability probes so desktop startup stays fast.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Default timeout for metadata/mount/commit operations.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Longer timeout for tree import and export operations.
const BULK_TIMEOUT: Duration = Duration::from_secs(120);

/// Default LayerFS caller identity sent via `--caller` / `LAYERFS_CALLER`.
pub(crate) const DEFAULT_CALLER: &str = "cortana";
/// Default LayerFS store name inside Cortana's isolated `LAYERFS_ROOT`.
pub(crate) const DEFAULT_STORE: &str = "cortana";

/// Resolved runtime settings for the optional LayerFS workspace backend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LayerfsConfig {
    /// Whether `[code_agent.layerfs].enabled` is true.
    pub(crate) enabled: bool,
    /// LayerFS executable name or resolved path (default: `"layerfs"`).
    pub(crate) command: PathBuf,
    /// Isolated LayerFS home root passed via `LAYERFS_ROOT`.
    pub(crate) root: PathBuf,
    /// Parent directory for host workspace mounts (always outside `data_dir`).
    pub(crate) mount_root: PathBuf,
}

/// Live LayerFS platform and binary availability reported to Desktop Protocol v4 and tools.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LayerfsAvailability {
    /// Whether the running backend loaded `[code_agent.layerfs].enabled = true`.
    pub(crate) enabled: bool,
    /// Whether `layerfs` is usable on this host right now.
    pub(crate) available: bool,
    /// Whether this operating system supports direct LayerFS host mounts.
    pub(crate) platform_supported: bool,
    /// Parsed `layerfs` version (for example `"2.0.1"`), when detected.
    pub(crate) version: Option<String>,
    /// Concise user-facing explanation when unavailable.
    pub(crate) reason: Option<String>,
}

impl LayerfsAvailability {
    /// Availability state for a disabled backend with optional probe metadata.
    pub(crate) fn probe(config: &LayerfsConfig) -> Self {
        if !platform_supported() {
            return Self {
                enabled: config.enabled,
                available: false,
                platform_supported: false,
                version: None,
                reason: Some("当前平台不支持直接运行 LayerFS 宿主机挂载".into()),
            };
        }
        match probe_version_sync(&config.command) {
            Ok(version) => Self {
                enabled: config.enabled,
                available: true,
                platform_supported: true,
                version: Some(version),
                reason: None,
            },
            Err(reason) => Self {
                enabled: config.enabled,
                available: false,
                platform_supported: true,
                version: None,
                reason: Some(reason),
            },
        }
    }
}

/// Whether this OS supports native LayerFS host workspace mounts.
pub(crate) fn platform_supported() -> bool {
    cfg!(any(target_os = "macos", target_os = "linux", windows))
}

/// Structured error returned by LayerFS CLI invocations.
#[derive(Debug)]
pub(crate) enum LayerfsError {
    /// Native host mounts are unsupported on this platform (for example Windows).
    UnsupportedPlatform,
    /// The configured `layerfs` executable could not be found or executed.
    CommandMissing(String),
    /// LayerFS returned a structured refusal or non-zero exit code.
    Cli {
        code: String,
        message: String,
        exit_code: Option<i32>,
    },
    /// Command exceeded its execution deadline.
    Timeout(String),
    /// I/O error preparing paths or reading output.
    Io(std::io::Error),
    /// Unexpected or malformed JSON output from LayerFS.
    Parse(String),
    /// Invalid caller input or invariant violation.
    Invalid(String),
}

impl LayerfsError {
    /// Structured LayerFS error code when the failure came from the CLI (e.g., `"NotFound"`).
    pub(crate) fn cli_code(&self) -> Option<&str> {
        match self {
            Self::Cli { code, .. } => Some(code.as_str()),
            _ => None,
        }
    }
}

impl fmt::Display for LayerfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform => write!(f, "当前平台不支持直接运行 LayerFS 宿主机挂载"),
            Self::CommandMissing(detail) => write!(f, "无法启动 layerfs 命令：{detail}"),
            Self::Cli {
                code,
                message,
                exit_code,
            } => match exit_code {
                Some(exit) if !code.is_empty() => {
                    write!(f, "LayerFS 错误 ({code}, exit {exit}): {message}")
                }
                _ if !code.is_empty() => write!(f, "LayerFS 错误 ({code}): {message}"),
                _ => write!(f, "LayerFS 错误: {message}"),
            },
            Self::Timeout(cmd) => write!(f, "LayerFS 命令执行超时：{cmd}"),
            Self::Io(err) => write!(f, "I/O 错误：{err}"),
            Self::Parse(msg) => write!(f, "无法解析 LayerFS 输出：{msg}"),
            Self::Invalid(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for LayerfsError {}

impl From<std::io::Error> for LayerfsError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// Mounted host workspace details returned by `layerfs workspace mount`.
#[derive(Clone, Debug)]
pub(crate) struct MountOutput {
    pub(crate) workspace: String,
    pub(crate) path: PathBuf,
    pub(crate) commit: String,
}

/// Uncommitted workspace status returned by `layerfs workspace status`.
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct WorkspaceStatusOutput {
    pub(crate) branch: Option<String>,
    pub(crate) commit: Option<String>,
    pub(crate) branch_head: Option<String>,
    pub(crate) branch_moved: bool,
    pub(crate) has_changes: bool,
    pub(crate) changes_count: u64,
    pub(crate) state: Option<String>,
}

/// Result of `layerfs workspace commit`.
#[derive(Clone, Debug)]
pub(crate) struct CommitOutput {
    pub(crate) commit: String,
    pub(crate) unchanged: bool,
}

/// Result of `layerfs workspace doctor`.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct DoctorOutput {
    pub(crate) ok: bool,
    pub(crate) status: Option<String>,
    pub(crate) message: Option<String>,
}

/// One changed path returned by `layerfs commit diff`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DiffItem {
    /// Relative path inside the repository (normalized without leading `/`).
    pub(crate) path: String,
    /// One of `"added"`, `"modified"`, or `"deleted"`.
    pub(crate) change: String,
    /// Entry kind reported by LayerFS (`"file"`, `"dir"`, `"symlink"`).
    pub(crate) entry_type: String,
    /// Whether file content changed.
    pub(crate) content: bool,
    /// Whether metadata changed.
    pub(crate) metadata: bool,
    /// Optional unified diff patch when requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) patch: Option<String>,
}

/// Thin async client for the local `layerfs` CLI binary.
#[derive(Clone, Debug)]
pub(crate) struct LayerfsCli {
    command: PathBuf,
    root: PathBuf,
    caller: String,
    store: String,
    #[cfg(windows)]
    mount_root: PathBuf,
}

impl LayerfsCli {
    /// Create a CLI client bound to a resolved [`LayerfsConfig`].
    pub(crate) fn new(config: &LayerfsConfig) -> Self {
        Self {
            #[cfg(windows)]
            command: resolve_executable(&config.command).unwrap_or_else(|| config.command.clone()),
            #[cfg(not(windows))]
            command: config.command.clone(),
            root: config.root.clone(),
            caller: DEFAULT_CALLER.to_owned(),
            store: DEFAULT_STORE.to_owned(),
            #[cfg(windows)]
            mount_root: config.mount_root.clone(),
        }
    }

    /// Configured store name inside `LAYERFS_ROOT`.
    pub(crate) fn store_name(&self) -> &str {
        &self.store
    }

    #[cfg(not(windows))]
    /// Probe availability asynchronously (`layerfs --version`).
    pub(crate) async fn probe(&self, enabled: bool) -> LayerfsAvailability {
        if !platform_supported() {
            return LayerfsAvailability {
                enabled,
                available: false,
                platform_supported: false,
                version: None,
                reason: Some(
                    "当前平台不支持直接运行 LayerFS 宿主机挂载（Windows 需通过 WSL2 运行）".into(),
                ),
            };
        }
        let mut cmd = Command::new(&self.command);
        cmd.arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        match timeout(PROBE_TIMEOUT, cmd.output()).await {
            Ok(Ok(out)) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout);
                match parse_version(&text) {
                    Some(version) => LayerfsAvailability {
                        enabled,
                        available: true,
                        platform_supported: true,
                        version: Some(version),
                        reason: None,
                    },
                    None => LayerfsAvailability {
                        enabled,
                        available: false,
                        platform_supported: true,
                        version: None,
                        reason: Some(format!("无法识别 layerfs 版本输出：{}", text.trim())),
                    },
                }
            }
            Ok(Ok(out)) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let detail = stderr.trim();
                LayerfsAvailability {
                    enabled,
                    available: false,
                    platform_supported: true,
                    version: None,
                    reason: Some(if detail.is_empty() {
                        format!("layerfs --version 退出码 {:?}", out.status.code())
                    } else {
                        detail.to_owned()
                    }),
                }
            }
            Ok(Err(err)) => LayerfsAvailability {
                enabled,
                available: false,
                platform_supported: true,
                version: None,
                reason: Some(missing_reason(&self.command, &err)),
            },
            Err(_) => LayerfsAvailability {
                enabled,
                available: false,
                platform_supported: true,
                version: None,
                reason: Some("检测 layerfs 版本超时".into()),
            },
        }
    }

    /// Initialize Cortana's isolated LayerFS home and default store idempotently.
    pub(crate) async fn ensure_home_and_store(&self) -> Result<(), LayerfsError> {
        if !platform_supported() {
            return Err(LayerfsError::UnsupportedPlatform);
        }
        #[cfg(windows)]
        windows::prepare_root(&self.root)?;
        #[cfg(not(windows))]
        std::fs::create_dir_all(&self.root)?;
        match self.run_json(&["home", "init"], DEFAULT_TIMEOUT).await {
            Ok(_) => {}
            Err(err) if err.cli_code() == Some("Exists") => {}
            Err(err) => return Err(err),
        }
        match self
            .run_json(&["store", "create", &self.store], DEFAULT_TIMEOUT)
            .await
        {
            Ok(_) => {}
            Err(err) if err.cli_code() == Some("Exists") => {}
            Err(err) => return Err(err),
        }
        Ok(())
    }

    /// Import a pre-filtered staging folder into a new LayerFS project.
    pub(crate) async fn project_init(
        &self,
        project: &str,
        staged_folder: &Path,
    ) -> Result<String, LayerfsError> {
        #[cfg(windows)]
        windows::encode_staging(staged_folder)?;
        let folder = path_str(staged_folder)?;
        let value = self
            .run_json(&["project", "init", project, folder], BULK_TIMEOUT)
            .await?;
        require_str(&value, "commit", "project init")
    }

    /// Delete (retire) a LayerFS project once no workspace holds it.
    pub(crate) async fn project_delete(&self, project: &str) -> Result<(), LayerfsError> {
        match self
            .run_json(&["project", "delete", project], DEFAULT_TIMEOUT)
            .await
        {
            Ok(_) => Ok(()),
            Err(err) if err.cli_code() == Some("NotFound") => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Reclaim dead bytes from Cortana's LayerFS store via `layerfs store compact`.
    pub(crate) async fn store_compact(&self) -> Result<u64, LayerfsError> {
        let value = self
            .run_json(&["store", "compact", &self.store], BULK_TIMEOUT)
            .await?;
        Ok(value
            .get("freed_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(0))
    }

    /// Export one committed path (file, symlink, or folder) from a branch commit to `dest`.
    #[cfg(not(windows))]
    pub(crate) async fn project_export_path(
        &self,
        project: &str,
        branch: &str,
        dest: &Path,
        commit: &str,
        rel_path: &str,
    ) -> Result<(), LayerfsError> {
        let dest = path_str(dest)?;
        let abs_repo_path = format!("/{}", rel_path.trim_start_matches('/'));
        self.run_json(
            &[
                "project",
                "export",
                project,
                dest,
                "--branch",
                branch,
                "--at",
                commit,
                "--path",
                &abs_repo_path,
            ],
            BULK_TIMEOUT,
        )
        .await?;
        Ok(())
    }

    /// Fork a new branch from `from_branch`, optionally pinned to commit `at_commit`.
    pub(crate) async fn branch_fork(
        &self,
        project: &str,
        new_branch: &str,
        from_branch: &str,
        at_commit: Option<&str>,
    ) -> Result<String, LayerfsError> {
        let mut args = vec!["branch", "fork", project, new_branch, from_branch];
        if let Some(at) = at_commit {
            args.push("--at");
            args.push(at);
        }
        let value = self.run_json(&args, DEFAULT_TIMEOUT).await?;
        require_str(&value, "commit", "branch fork")
    }

    /// Fetch the current head commit of a branch.
    #[cfg(not(windows))]
    pub(crate) async fn branch_get(
        &self,
        project: &str,
        branch: &str,
    ) -> Result<String, LayerfsError> {
        let value = self
            .run_json(&["branch", "get", project, branch], DEFAULT_TIMEOUT)
            .await?;
        require_str(&value, "commit", "branch get")
    }

    /// Remove a branch (ignoring `NotFound` for idempotent cleanup).
    pub(crate) async fn branch_remove(
        &self,
        project: &str,
        branch: &str,
    ) -> Result<(), LayerfsError> {
        match self
            .run_json(&["branch", "remove", project, branch], DEFAULT_TIMEOUT)
            .await
        {
            Ok(_) => Ok(()),
            Err(err) if err.cli_code() == Some("NotFound") => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Mount a branch on this host at `mount_path` with workspace name `name`.
    #[cfg(not(windows))]
    pub(crate) async fn workspace_mount(
        &self,
        project: &str,
        branch: &str,
        mount_path: &Path,
        name: &str,
    ) -> Result<MountOutput, LayerfsError> {
        std::fs::create_dir_all(mount_path)?;
        let path_arg = path_str(mount_path)?;
        let value = self
            .run_json(
                &[
                    "workspace",
                    "mount",
                    project,
                    branch,
                    "--host",
                    "--path",
                    path_arg,
                    "--name",
                    name,
                ],
                DEFAULT_TIMEOUT,
            )
            .await?;
        let workspace = require_str(&value, "workspace", "workspace mount")?;
        let path = PathBuf::from(require_str(&value, "path", "workspace mount")?);
        let commit = value
            .get("commit")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        Ok(MountOutput {
            workspace,
            path,
            commit,
        })
    }

    /// Query uncommitted status of a mounted workspace.
    #[cfg(not(windows))]
    pub(crate) async fn workspace_status(
        &self,
        workspace: &str,
    ) -> Result<WorkspaceStatusOutput, LayerfsError> {
        let value = self
            .run_json(&["workspace", "status", workspace], DEFAULT_TIMEOUT)
            .await?;
        let changes_count = value
            .get("changes_count")
            .and_then(Value::as_u64)
            .or_else(|| {
                value
                    .get("changes")
                    .and_then(Value::as_array)
                    .map(|arr| arr.len() as u64)
            })
            .or_else(|| value.get("changes").and_then(Value::as_u64))
            .unwrap_or(0);
        let has_changes = value
            .get("changes")
            .and_then(Value::as_bool)
            .unwrap_or(changes_count > 0);
        Ok(WorkspaceStatusOutput {
            branch: value
                .get("branch")
                .and_then(Value::as_str)
                .map(str::to_owned),
            commit: value
                .get("commit")
                .and_then(Value::as_str)
                .map(str::to_owned),
            branch_head: value
                .get("branch_head")
                .and_then(Value::as_str)
                .map(str::to_owned),
            branch_moved: value
                .get("branch_moved")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            has_changes,
            changes_count,
            state: value
                .get("state")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    /// Check workspace health via `layerfs workspace doctor`.
    #[cfg(not(windows))]
    pub(crate) async fn workspace_doctor(
        &self,
        workspace: &str,
    ) -> Result<DoctorOutput, LayerfsError> {
        let value = self
            .run_json(&["workspace", "doctor", workspace], DEFAULT_TIMEOUT)
            .await?;
        let status = value
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let ok = value
            .get("ok")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| status.as_deref() == Some("ok"));
        Ok(DoctorOutput {
            ok,
            status,
            message: value
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    /// Commit all changes in a workspace (including untracked files) onto its branch.
    #[cfg(not(windows))]
    pub(crate) async fn workspace_commit(
        &self,
        workspace: &str,
        message: &str,
    ) -> Result<CommitOutput, LayerfsError> {
        let value = self
            .run_json(
                &["workspace", "commit", workspace, "-m", message],
                DEFAULT_TIMEOUT,
            )
            .await?;
        let commit = require_str(&value, "commit", "workspace commit")?;
        let unchanged = value
            .get("unchanged")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Ok(CommitOutput { commit, unchanged })
    }

    /// Unmount a workspace.
    #[cfg(not(windows))]
    pub(crate) async fn workspace_unmount(
        &self,
        workspace: &str,
        discard: bool,
        force: bool,
    ) -> Result<(), LayerfsError> {
        let mut args = vec!["workspace", "unmount", workspace];
        if discard {
            args.push("--discard");
        }
        if force {
            args.push("--force");
        }
        match self.run_json(&args, DEFAULT_TIMEOUT).await {
            Ok(_) => Ok(()),
            Err(err) if err.cli_code() == Some("NotFound") => Ok(()),
            Err(err) => Err(err),
        }
    }

    /// Paginated commit diff between `from_ref` and `to_ref`.
    #[cfg(not(windows))]
    pub(crate) async fn commit_diff(
        &self,
        project: &str,
        to_ref: &str,
        from_ref: &str,
        with_patch: bool,
    ) -> Result<Vec<DiffItem>, LayerfsError> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..200 {
            let mut args = vec![
                "commit", "diff", project, to_ref, "--from", from_ref, "--limit", "1000",
            ];
            if with_patch {
                args.push("--with");
                args.push("patch");
            }
            if let Some(ref c) = cursor {
                args.push("--cursor");
                args.push(c);
            }
            let value = self.run_json(&args, DEFAULT_TIMEOUT).await?;
            let page = value
                .get("items")
                .and_then(Value::as_array)
                .ok_or_else(|| LayerfsError::Parse("commit diff missing items array".into()))?;
            for entry in page {
                let raw_path = entry
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| LayerfsError::Parse("commit diff item missing path".into()))?;
                let path = raw_path.trim_start_matches('/').to_owned();
                if path.is_empty() {
                    continue;
                }
                let change = entry
                    .get("change")
                    .and_then(Value::as_str)
                    .unwrap_or("modified")
                    .to_owned();
                let entry_type = entry
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("file")
                    .to_owned();
                let content = entry
                    .get("content")
                    .and_then(Value::as_bool)
                    .unwrap_or(change != "deleted");
                let metadata = entry
                    .get("metadata")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let patch = entry
                    .get("patch")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                items.push(DiffItem {
                    path,
                    change,
                    entry_type,
                    content,
                    metadata,
                    patch,
                });
            }
            cursor = value
                .get("next_cursor")
                .and_then(Value::as_str)
                .filter(|c| !c.is_empty())
                .map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        Ok(items)
    }

    async fn run_json(&self, args: &[&str], limit: Duration) -> Result<Value, LayerfsError> {
        if !platform_supported() {
            return Err(LayerfsError::UnsupportedPlatform);
        }
        let mut cmd = Command::new(&self.command);
        cmd.args(args)
            .args(["--json", "--detail", "--caller", &self.caller])
            .env("LAYERFS_ROOT", &self.root)
            .env("LAYERFS_CALLER", &self.caller)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let label = args.iter().take(2).copied().collect::<Vec<_>>().join(" ");
        let output = timeout(limit, cmd.output())
            .await
            .map_err(|_| LayerfsError::Timeout(label.clone()))?
            .map_err(|err| LayerfsError::CommandMissing(missing_reason(&self.command, &err)))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let trimmed = stdout.trim();
        let trimmed_err = stderr.trim();
        let parsed_stdout = if trimmed.is_empty() {
            None
        } else {
            serde_json::from_str::<Value>(trimmed).ok()
        };

        if output.status.success() {
            return parsed_stdout.ok_or_else(|| {
                LayerfsError::Parse(format!(
                    "`layerfs {label}` 返回非 JSON 输出：{}",
                    excerpt(trimmed, 240)
                ))
            });
        }

        // LayerFS v2.0.1 emits structured JSON errors to stderr (and sometimes stdout).
        let parsed_err = parsed_stdout.or_else(|| {
            if trimmed_err.is_empty() {
                None
            } else {
                serde_json::from_str::<Value>(trimmed_err).ok()
            }
        });
        if let Some(val) = parsed_err
            && let Some(code) = val.get("error").and_then(Value::as_str)
        {
            let message = val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or(code)
                .to_owned();
            return Err(LayerfsError::Cli {
                code: code.to_owned(),
                message,
                exit_code: output.status.code(),
            });
        }

        let fallback = if !trimmed_err.is_empty() {
            trimmed_err.to_owned()
        } else if !trimmed.is_empty() {
            trimmed.to_owned()
        } else {
            format!("`layerfs {label}` 执行失败")
        };
        Err(LayerfsError::Cli {
            code: String::new(),
            message: excerpt(&fallback, 400),
            exit_code: output.status.code(),
        })
    }
}

fn resolve_executable(command: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    let owned = if command.extension().is_none() {
        command.with_extension("exe")
    } else {
        command.to_owned()
    };
    #[cfg(windows)]
    let command = owned.as_path();
    if command.components().count() > 1 || command.is_absolute() {
        return command.is_file().then(|| command.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(command);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn probe_version_sync(command: &Path) -> Result<String, String> {
    let Some(resolved) = resolve_executable(command) else {
        return Err(missing_reason(
            command,
            &std::io::Error::new(std::io::ErrorKind::NotFound, "not found"),
        ));
    };
    #[cfg(windows)]
    windows::probe_host(&resolved)?;
    probe_output(&resolved, command, &["--version"]).and_then(|text| {
        parse_version(&text).ok_or_else(|| format!("无法识别 layerfs 版本输出：{}", text.trim()))
    })
}

fn probe_output(resolved: &Path, command: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = std::process::Command::new(resolved);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let mut child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| missing_reason(resolved, &err))?;
    let deadline = std::time::Instant::now() + PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("检测 layerfs 版本超时".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(15)),
            Err(err) => return Err(missing_reason(command, &err)),
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|err| missing_reason(command, &err))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("layerfs --version 退出码 {:?}", output.status.code())
        } else {
            detail.to_owned()
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_version(stdout: &str) -> Option<String> {
    let line = stdout.lines().next()?.trim();
    if line.is_empty() {
        return None;
    }
    let rest = line
        .strip_prefix("layerfs ")
        .or_else(|| line.strip_prefix("layerfs-"))
        .unwrap_or(line)
        .trim();
    let token = rest.split_whitespace().next()?;
    if token.chars().any(|c| c.is_ascii_digit()) {
        Some(token.to_owned())
    } else {
        None
    }
}

fn missing_reason(_command: &Path, err: &std::io::Error) -> String {
    if err.kind() == std::io::ErrorKind::NotFound {
        "未找到 layerfs 可执行文件，请安装 LayerFS 或在设置中指定正确命令。".into()
    } else {
        format!("无法执行 layerfs（{}）", err.kind())
    }
}

fn path_str(path: &Path) -> Result<&str, LayerfsError> {
    path.to_str()
        .ok_or_else(|| LayerfsError::Invalid(format!("路径包含无效 UTF-8：{}", path.display())))
}

fn require_str(value: &Value, key: &str, op: &str) -> Result<String, LayerfsError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| LayerfsError::Parse(format!("layerfs {op} 缺少字段 `{key}`")))
}

fn excerpt(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}
