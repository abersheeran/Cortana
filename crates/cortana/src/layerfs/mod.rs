//! Optional LayerFS workspace backend managed centrally by Cortana.
//!
//! Cortana owns workspace creation (filtered import), prepared baseline commits, CoW
//! parallel forking, stage snapshots and rollback (including untracked files),
//! conflict-checked safe delivery, mount recovery, and cleanup. Claude Code and Codex
//! simply execute inside their assigned mounted workspace directories.

pub(crate) mod cli;
mod deliver;
mod stage;
mod store;
mod tools;

#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex as StdMutex, RwLock},
};

use cortana_core::{RunContext, Tool};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::{
    claude_prompts::Owners,
    code_agents::CodeAgentId,
    policy::{LocalPaths, LocalPolicy, PathClass, hidden_path, under},
};

use cli::LayerfsCli;
pub(crate) use cli::{LayerfsAvailability, LayerfsConfig, LayerfsError};
use deliver::{
    apply_delivery_ops, classify_diff_items, create_delivery_backup, prepare_delivery_plan,
    rollback_pending_delivery,
};
use stage::{scan_source_manifest, stage_source, validate_import_source};
use store::{Ledger, ProjectRecord, SnapshotRecord, WorkspaceRecord, WorkspaceState, now_ms};

/// RAII cleanup guard for transient staging and export scratch directories.
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// RAII busy lease held while a Code Agent turn is actively executing inside a workspace.
///
/// Automatically decrements the workspace's active-turn count on drop, even if the turn future
/// is cancelled or unwinds before `after_tool_call` runs.
pub(crate) struct BusyWorkspaceGuard {
    inner: Arc<Inner>,
    workspace_id: String,
}

impl Drop for BusyWorkspaceGuard {
    fn drop(&mut self) {
        let mut busy = self.inner.busy.lock().unwrap();
        if let Some(count) = busy.get_mut(&self.workspace_id) {
            if *count <= 1 {
                busy.remove(&self.workspace_id);
            } else {
                *count -= 1;
            }
        }
    }
}

/// Read-only metadata linking a Code Agent session to its LayerFS workspace and source repository.
#[derive(Clone, Debug)]
pub(crate) struct LayerfsSessionMeta {
    pub(crate) workspace_id: String,
    pub(crate) project_id: String,
    pub(crate) source_root: PathBuf,
    pub(crate) mount_path: PathBuf,
    pub(crate) state: WorkspaceState,
}

/// Centralized manager for Cortana's optional LayerFS workspace lifecycle.
#[derive(Clone)]
pub(crate) struct LayerfsManager(Arc<Inner>);

struct Inner {
    config: LayerfsConfig,
    cli: LayerfsCli,
    data_dir: PathBuf,
    ledger_path: PathBuf,
    backup_root: PathBuf,
    local_policy: LocalPolicy,
    owners: Arc<Owners>,
    lock: Mutex<()>,
    busy: StdMutex<HashMap<String, usize>>,
    availability: RwLock<LayerfsAvailability>,
}

impl LayerfsManager {
    /// Construct a manager and probe initial LayerFS platform/binary availability.
    pub(crate) fn new(
        config: LayerfsConfig,
        data_dir: &Path,
        local_policy: LocalPolicy,
        owners: Arc<Owners>,
    ) -> Self {
        let cli = LayerfsCli::new(&config);
        let initial = LayerfsAvailability::probe(&config);
        Self(Arc::new(Inner {
            config,
            cli,
            data_dir: data_dir.to_path_buf(),
            ledger_path: data_dir.join("layerfs-workspaces.json"),
            backup_root: data_dir.join("layerfs").join("delivery-backups"),
            local_policy,
            owners,
            lock: Mutex::new(()),
            busy: StdMutex::new(HashMap::new()),
            availability: RwLock::new(initial),
        }))
    }

    /// Whether `[code_agent.layerfs].enabled` is true for this backend process.
    pub(crate) fn enabled(&self) -> bool {
        self.0.config.enabled
    }

    /// Acquire a RAII busy lease for `workspace_id` while a Code Agent turn is running inside it.
    pub(crate) fn acquire_busy(&self, workspace_id: &str) -> BusyWorkspaceGuard {
        let mut busy = self.0.busy.lock().unwrap();
        *busy.entry(workspace_id.to_owned()).or_insert(0) += 1;
        BusyWorkspaceGuard {
            inner: Arc::clone(&self.0),
            workspace_id: workspace_id.to_owned(),
        }
    }

    /// Whether any Code Agent turn is currently executing inside `workspace_id`.
    pub(crate) fn is_busy(&self, workspace_id: &str) -> bool {
        self.0
            .busy
            .lock()
            .unwrap()
            .get(workspace_id)
            .copied()
            .unwrap_or(0)
            > 0
    }

    fn require_not_busy(&self, workspace_id: &str, action: &str) -> Result<(), LayerfsError> {
        if self.is_busy(workspace_id) {
            return Err(LayerfsError::Invalid(format!(
                "工作区 `{workspace_id}` 正在运行 Code Agent，禁止执行 `{action}`。请等待当前会话结束后再操作。"
            )));
        }
        Ok(())
    }

    /// Look up LayerFS workspace/source metadata for a Code Agent session without invoking the CLI.
    pub(crate) fn session_metadata(
        &self,
        agent: CodeAgentId,
        session_id: &str,
        recorded_cwd: Option<&Path>,
    ) -> Option<LayerfsSessionMeta> {
        let ledger = Ledger::load(&self.0.ledger_path).ok()?;
        let ws = ledger
            .find_workspace_for_session(agent, session_id)
            .or_else(|| {
                let cwd = recorded_cwd?;
                ledger.find_workspace_by_path(cwd).or_else(|| {
                    let resolved = fs::canonicalize(cwd).ok()?;
                    ledger.find_workspace_by_path(&resolved)
                })
            })?;
        let project = ledger.find_project(&ws.project_id)?;
        Some(LayerfsSessionMeta {
            workspace_id: ws.id.clone(),
            project_id: project.id.clone(),
            source_root: project.source_root.clone(),
            mount_path: ws.mount_path.clone(),
            state: ws.state,
        })
    }

    /// Return all recorded LayerFS workspace mount paths whose `source_root` (or `mount_path`) is
    /// related to `query_cwd` (same directory, parent, or descendant), without invoking the CLI.
    pub(crate) fn matching_mount_paths_for_cwd(&self, query_cwd: &Path) -> Vec<PathBuf> {
        let Ok(ledger) = Ledger::load(&self.0.ledger_path) else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut mounts = Vec::new();
        for ws in &ledger.workspaces {
            let source_matches = ledger
                .find_project(&ws.project_id)
                .is_some_and(|proj| paths_related(&proj.source_root, query_cwd));
            let mount_matches = paths_related(&ws.mount_path, query_cwd);
            if (source_matches || mount_matches) && seen.insert(ws.mount_path.clone()) {
                mounts.push(ws.mount_path.clone());
            }
        }
        mounts
    }

    /// Guard Code Agent tool calls when LayerFS is turned OFF (`enabled = false`) so old
    /// LayerFS-managed sessions or paths inside `mount_root` cannot silently write into
    /// unmounted/empty mount directories.
    pub(crate) fn guard_when_disabled(
        &self,
        agent: CodeAgentId,
        session: Option<&str>,
        recorded_cwd: Option<&Path>,
        explicit_cwd: Option<&Path>,
    ) -> Result<(), LayerfsError> {
        let ledger = Ledger::load(&self.0.ledger_path).unwrap_or_default();

        if let Some(sid) = session {
            if let Some(ws) = ledger.find_workspace_for_session(agent, sid) {
                let source_hint = ledger
                    .find_project(&ws.project_id)
                    .map(|p| p.source_root.display().to_string())
                    .unwrap_or_else(|| "源项目目录".to_owned());
                return Err(LayerfsError::Invalid(format!(
                    "LayerFS 已关闭，禁止续接旧的 LayerFS 受管会话 `{sid}`（工作区 `{}`，原挂载点 `{}`），防止误写入未挂载的空目录。请重新开启「设置 → Code Agent → LayerFS」后再续接，或直接在源目录 `{source_hint}` 开启新会话。",
                    ws.id,
                    ws.mount_path.display()
                )));
            }
            if let Some(cwd) = recorded_cwd {
                if let Some(ws) = find_ws_any_path(&ledger, cwd) {
                    let source_hint = ledger
                        .find_project(&ws.project_id)
                        .map(|p| p.source_root.display().to_string())
                        .unwrap_or_else(|| "源项目目录".to_owned());
                    return Err(LayerfsError::Invalid(format!(
                        "LayerFS 已关闭，会话 `{sid}` 记录的工作目录 `{}` 属于 LayerFS 工作区 `{}`，已阻止续接以防误写入未挂载的空目录。请重新开启 LayerFS 后再续接，或在源目录 `{source_hint}` 开启新会话。",
                        cwd.display(),
                        ws.id
                    )));
                }
                if self.is_layerfs_managed_dir(cwd) {
                    return Err(LayerfsError::Invalid(format!(
                        "LayerFS 已关闭，会话 `{sid}` 记录的工作目录 `{}` 位于 LayerFS 挂载/存储目录内，已阻止续接以防误写入未挂载的空目录。请重新开启 LayerFS 后再续接，或在源项目目录开启新会话。",
                        cwd.display()
                    )));
                }
            }
        }

        if let Some(cwd) = explicit_cwd {
            if let Some(ws) = find_ws_any_path(&ledger, cwd) {
                let source_hint = ledger
                    .find_project(&ws.project_id)
                    .map(|p| p.source_root.display().to_string())
                    .unwrap_or_else(|| "源项目目录".to_owned());
                return Err(LayerfsError::Invalid(format!(
                    "LayerFS 已关闭，禁止在 LayerFS 工作区挂载目录 `{}`（工作区 `{}`）中启动会话，防止误写入未挂载的空目录。请在源目录 `{source_hint}` 开启新会话，或重新开启 LayerFS。",
                    cwd.display(),
                    ws.id
                )));
            }
            if self.is_layerfs_managed_dir(cwd) {
                return Err(LayerfsError::Invalid(format!(
                    "LayerFS 已关闭，禁止在 LayerFS 挂载/存储目录 `{}` 中启动会话，防止误写入未挂载的空目录。请在源项目目录开启新会话，或重新开启 LayerFS。",
                    cwd.display()
                )));
            }
        }

        Ok(())
    }

    fn is_layerfs_managed_dir(&self, candidate: &Path) -> bool {
        let resolved_cand =
            fs::canonicalize(candidate).unwrap_or_else(|_| normalize_lex(candidate));
        for root in [&self.0.config.mount_root, &self.0.config.root] {
            let resolved_root = fs::canonicalize(root).unwrap_or_else(|_| normalize_lex(root));
            if under(candidate, root)
                || under(&resolved_cand, root)
                || under(&resolved_cand, &resolved_root)
            {
                return true;
            }
        }
        false
    }

    /// Re-probe LayerFS binary and platform availability asynchronously.
    pub(crate) async fn refresh_availability(&self) -> LayerfsAvailability {
        let fresh = self.0.cli.probe(self.0.config.enabled).await;
        *self.0.availability.write().unwrap() = fresh.clone();
        fresh
    }

    /// Return the `layerfs_workspace` tool when LayerFS is enabled, or an empty list when disabled.
    pub(crate) fn tools(&self) -> Vec<Arc<dyn Tool>> {
        if !self.enabled() {
            return Vec::new();
        }
        vec![tools::workspace_tool(self.clone())]
    }

    /// Fail fast with a clear error whenever LayerFS is enabled but unavailable.
    async fn require_available(&self) -> Result<(), LayerfsError> {
        let avail = self.refresh_availability().await;
        if !avail.platform_supported {
            return Err(LayerfsError::UnsupportedPlatform);
        }
        if !avail.available {
            return Err(LayerfsError::CommandMissing(
                avail.reason.unwrap_or_else(|| "layerfs 不可用".to_owned()),
            ));
        }
        Ok(())
    }

    fn excluded_roots(&self, extra: Option<&Path>) -> Vec<PathBuf> {
        let mut roots = vec![
            self.0.data_dir.clone(),
            self.0.config.root.clone(),
            self.0.config.mount_root.clone(),
            self.0.backup_root.clone(),
        ];
        if let Some(p) = extra {
            roots.push(p.to_path_buf());
        }
        roots
    }

    fn sanitize_slug(raw: Option<&str>, fallback: &str) -> String {
        let cleaned: String = raw
            .unwrap_or(fallback)
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let trimmed = cleaned.trim_matches('-');
        let mut out = String::new();
        let mut prev_dash = false;
        for c in trimmed.chars() {
            if c == '-' {
                if !prev_dash && !out.is_empty() {
                    out.push('-');
                }
                prev_dash = true;
            } else {
                out.push(c);
                prev_dash = false;
            }
            if out.len() >= 24 {
                break;
            }
        }
        let out = out.trim_matches('-');
        if out.is_empty() {
            fallback.to_owned()
        } else {
            out.to_owned()
        }
    }

    /// Inspect runtime availability, active projects/workspaces, mount health, and pending recoveries.
    pub(crate) async fn status(
        &self,
        workspace_filter: Option<&str>,
        project_filter: Option<&str>,
    ) -> Result<Value, LayerfsError> {
        let availability = self.refresh_availability().await;
        let _guard = self.0.lock.lock().await;
        let ledger = Ledger::load(&self.0.ledger_path)?;

        let projects: Vec<Value> = ledger
            .projects
            .iter()
            .filter(|p| project_filter.is_none_or(|f| p.id == f || p.layerfs_project == f))
            .map(|p| {
                json!({
                    "id": p.id,
                    "layerfs_project": p.layerfs_project,
                    "source_root": p.source_root,
                    "base_commit": p.base_commit,
                    "baseline_branch": p.baseline_branch,
                    "baseline_commit": p.baseline_commit,
                    "baseline_note": p.baseline_note,
                    "manifest_files": p.base_manifest.len(),
                    "superseded": p.superseded,
                    "excluded_count": p.excluded_count,
                    "created_at": p.created_at,
                })
            })
            .collect();

        let mut workspaces = Vec::new();
        for ws in &ledger.workspaces {
            if let Some(f) = workspace_filter
                && ws.id != f
                && ws.mount_name != f
                && ws.layerfs_workspace != f
            {
                continue;
            }
            if let Some(f) = project_filter
                && ws.project_id != f
            {
                continue;
            }
            let live = if availability.available && ws.state != WorkspaceState::Archived {
                let status = self
                    .0
                    .cli
                    .workspace_status(&ws.layerfs_workspace)
                    .await
                    .ok();
                let doctor = self
                    .0
                    .cli
                    .workspace_doctor(&ws.layerfs_workspace)
                    .await
                    .ok();
                let mount_exists = ws.mount_path.is_dir();
                let healthy =
                    mount_exists && doctor.as_ref().is_some_and(|d| d.ok) && status.is_some();
                json!({
                    "healthy": healthy,
                    "mount_exists": mount_exists,
                    "status": status,
                    "doctor": doctor,
                })
            } else {
                json!({
                    "healthy": false,
                    "mount_exists": ws.mount_path.is_dir(),
                })
            };
            workspaces.push(json!({
                "id": ws.id,
                "project_id": ws.project_id,
                "layerfs_workspace": ws.layerfs_workspace,
                "branch": ws.branch,
                "mount_path": ws.mount_path,
                "base_commit": ws.base_commit,
                "last_commit": ws.last_commit,
                "title": ws.title,
                "state": ws.state,
                "busy": self.is_busy(&ws.id),
                "delivered_commit": ws.delivered_commit,
                "snapshots": ws.snapshots,
                "sessions": ws.sessions,
                "live": live,
            }));
        }

        let pending_deliveries: Vec<Value> = ledger
            .pending_deliveries
            .iter()
            .map(|p| {
                json!({
                    "tx_id": p.tx_id,
                    "workspace_id": p.workspace_id,
                    "source_root": p.source_root,
                    "delivery_commit": p.delivery_commit,
                    "items_count": p.items.len(),
                    "started_at": p.started_at,
                })
            })
            .collect();

        Ok(json!({
            "availability": availability,
            "mount_root": self.0.config.mount_root,
            "projects": projects,
            "workspaces": workspaces,
            "pending_deliveries": pending_deliveries,
        }))
    }

    /// Import `source` (or reuse an existing up-to-date project) and mount an isolated workspace.
    pub(crate) async fn create_workspace(
        &self,
        source: &Path,
        name: Option<&str>,
        from_baseline: bool,
        fresh_project: bool,
        include_ignored: bool,
    ) -> Result<Value, LayerfsError> {
        self.require_available().await?;
        self.0.cli.ensure_home_and_store().await?;

        let base_excluded = self.excluded_roots(None);
        let canonical_source =
            validate_import_source(source, &self.0.local_policy.paths, &base_excluded)?;

        let _guard = self.0.lock.lock().await;
        let mut ledger = Ledger::load(&self.0.ledger_path)?;

        let mut superseded_project_id: Option<String> = None;
        let existing_project = if fresh_project {
            None
        } else if let Some(candidate) = ledger
            .find_active_project_by_source(&canonical_source)
            .cloned()
        {
            if candidate.include_ignored != include_ignored {
                None
            } else {
                // Verify the source directory has not changed since this project was imported.
                let live_manifest = scan_source_manifest(
                    &canonical_source,
                    &self.0.local_policy.paths,
                    &base_excluded,
                    candidate.include_ignored,
                )?;
                if live_manifest == candidate.base_manifest {
                    Some(candidate)
                } else {
                    // Non-destructively retire the stale baseline for *new* sessions while leaving
                    // all existing workspaces and branches on the older project completely intact.
                    if let Some(proj_mut) = ledger.find_project_mut(&candidate.id) {
                        proj_mut.superseded = true;
                    }
                    superseded_project_id = Some(candidate.id);
                    None
                }
            }
        } else {
            None
        };

        let (project, imported_files, excluded_count, excluded_samples, reused_project) =
            if let Some(proj) = existing_project {
                (proj, 0usize, 0usize, Vec::new(), true)
            } else {
                let seq = ledger.next_id();
                let slug = Self::sanitize_slug(
                    canonical_source.file_name().and_then(|s| s.to_str()),
                    "repo",
                );
                let proj_id = format!("proj-{seq}");
                let layerfs_project = format!("{}/{slug}-{seq}", self.0.cli.store_name());

                fs::create_dir_all(&self.0.config.mount_root)?;
                let staging_dir = self
                    .0
                    .config
                    .mount_root
                    .join(format!(".staging-{seq}-{}", now_ms()));
                let _staging_guard = TempDirGuard(staging_dir.clone());
                let excluded_roots = self.excluded_roots(Some(&staging_dir));

                let staged = stage_source(
                    &canonical_source,
                    &staging_dir,
                    &self.0.local_policy.paths,
                    &excluded_roots,
                    include_ignored,
                )?;
                let base_commit = self
                    .0
                    .cli
                    .project_init(&layerfs_project, &staging_dir)
                    .await?;
                drop(_staging_guard);

                let record = ProjectRecord {
                    id: proj_id,
                    layerfs_project,
                    source_root: canonical_source.clone(),
                    created_at: now_ms(),
                    base_commit,
                    baseline_branch: None,
                    baseline_commit: None,
                    baseline_note: None,
                    base_manifest: staged.manifest,
                    include_ignored,
                    superseded: false,
                    excluded_count: staged.excluded_count,
                };
                ledger.projects.push(record.clone());
                ledger.save(&self.0.ledger_path)?;
                (
                    record,
                    staged.imported_files,
                    staged.excluded_count,
                    staged.excluded_samples,
                    false,
                )
            };

        let (from_branch, from_commit, reused_baseline) = if from_baseline
            && let (Some(b), Some(c)) = (&project.baseline_branch, &project.baseline_commit)
        {
            (b.clone(), Some(c.clone()), true)
        } else {
            ("main".to_owned(), Some(project.base_commit.clone()), false)
        };

        let ws = self
            .fork_and_mount_locked(
                &mut ledger,
                &project,
                &from_branch,
                from_commit.as_deref(),
                name,
            )
            .await?;

        Ok(json!({
            "project_id": project.id,
            "layerfs_project": project.layerfs_project,
            "workspace_id": ws.id,
            "layerfs_workspace": ws.layerfs_workspace,
            "branch": ws.branch,
            "mount_path": ws.mount_path,
            "source_root": project.source_root,
            "base_commit": ws.base_commit,
            "reused_project": reused_project,
            "reused_baseline": reused_baseline,
            "reimported_due_to_source_change": superseded_project_id.is_some(),
            "superseded_project_id": superseded_project_id,
            "imported_files": imported_files,
            "excluded_count": excluded_count,
            "excluded_samples": excluded_samples,
        }))
    }

    /// Commit prepared dependencies / build caches in a workspace as the project's shared `baseline`.
    pub(crate) async fn commit_baseline(
        &self,
        workspace_id: &str,
        message: Option<&str>,
    ) -> Result<Value, LayerfsError> {
        self.require_available().await?;
        let _guard = self.0.lock.lock().await;
        let mut ledger = Ledger::load(&self.0.ledger_path)?;

        let target_id = ledger
            .find_workspace(workspace_id)
            .ok_or_else(|| LayerfsError::Invalid(format!("未找到工作区：{workspace_id}")))?
            .id
            .clone();
        self.require_not_busy(&target_id, "baseline_commit")?;

        let ws = self.ensure_mounted_locked(&mut ledger, &target_id).await?;
        let project = ledger
            .find_project(&ws.project_id)
            .ok_or_else(|| LayerfsError::Invalid(format!("未找到项目：{}", ws.project_id)))?
            .clone();

        let msg = message
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or("prepared baseline");
        let commit_out = self
            .0
            .cli
            .workspace_commit(&ws.layerfs_workspace, msg)
            .await?;

        let seq = ledger.next_id();
        let baseline_branch = format!("baseline-{seq}");
        let baseline_commit = self
            .0
            .cli
            .branch_fork(
                &project.layerfs_project,
                &baseline_branch,
                &ws.branch,
                Some(&commit_out.commit),
            )
            .await?;

        let now = now_ms();
        if let Some(ws_mut) = ledger.find_workspace_mut(&ws.id) {
            ws_mut.last_commit = commit_out.commit.clone();
            ws_mut.updated_at = now;
        }
        if let Some(proj_mut) = ledger.find_project_mut(&project.id) {
            proj_mut.baseline_branch = Some(baseline_branch.clone());
            proj_mut.baseline_commit = Some(baseline_commit.clone());
            proj_mut.baseline_note = Some(msg.to_owned());
        }
        ledger.save(&self.0.ledger_path)?;

        Ok(json!({
            "project_id": project.id,
            "workspace_id": ws.id,
            "baseline_branch": baseline_branch,
            "baseline_commit": baseline_commit,
            "message": msg,
        }))
    }

    /// Fork a new parallel isolated workspace from a project baseline, workspace, or snapshot/commit.
    pub(crate) async fn fork_workspace(
        &self,
        project_id: Option<&str>,
        workspace_id: Option<&str>,
        name: Option<&str>,
        at: Option<&str>,
    ) -> Result<Value, LayerfsError> {
        self.require_available().await?;
        let _guard = self.0.lock.lock().await;
        let mut ledger = Ledger::load(&self.0.ledger_path)?;

        let (project, from_branch, from_commit) = if let Some(ws_id) = workspace_id {
            let ws = self.ensure_mounted_locked(&mut ledger, ws_id).await?;
            let project = ledger
                .find_project(&ws.project_id)
                .ok_or_else(|| LayerfsError::Invalid(format!("未找到项目：{}", ws.project_id)))?
                .clone();
            let (branch, commit) = if let Some(target) = at {
                let (snap_branch, snap_commit) = resolve_snapshot_target(&ws, target)?;
                (snap_branch, Some(snap_commit))
            } else {
                // Flush uncommitted changes on source workspace so the fork sees its full state.
                let status = self.0.cli.workspace_status(&ws.layerfs_workspace).await?;
                let commit = if status.has_changes {
                    let out = self
                        .0
                        .cli
                        .workspace_commit(&ws.layerfs_workspace, "auto-checkpoint before fork")
                        .await?;
                    if let Some(ws_mut) = ledger.find_workspace_mut(&ws.id) {
                        ws_mut.last_commit = out.commit.clone();
                        ws_mut.updated_at = now_ms();
                    }
                    out.commit
                } else {
                    ws.last_commit.clone()
                };
                (ws.branch.clone(), Some(commit))
            };
            (project, branch, commit)
        } else if let Some(proj_id) = project_id {
            let project = ledger
                .find_project(proj_id)
                .ok_or_else(|| LayerfsError::Invalid(format!("未找到项目：{proj_id}")))?
                .clone();
            let (branch, commit) = if let Some(target) = at {
                let from_b = project
                    .baseline_branch
                    .clone()
                    .unwrap_or_else(|| "main".to_owned());
                (from_b, Some(target.to_owned()))
            } else if let (Some(b), Some(c)) = (&project.baseline_branch, &project.baseline_commit)
            {
                (b.clone(), Some(c.clone()))
            } else {
                ("main".to_owned(), Some(project.base_commit.clone()))
            };
            (project, branch, commit)
        } else {
            return Err(LayerfsError::Invalid(
                "fork 操作需要提供 `project` 或 `workspace`。".into(),
            ));
        };

        let forked = self
            .fork_and_mount_locked(
                &mut ledger,
                &project,
                &from_branch,
                from_commit.as_deref(),
                name,
            )
            .await?;

        Ok(json!({
            "project_id": project.id,
            "workspace_id": forked.id,
            "layerfs_workspace": forked.layerfs_workspace,
            "branch": forked.branch,
            "mount_path": forked.mount_path,
            "forked_from_commit": forked.base_commit,
            "source_root": project.source_root,
        }))
    }

    /// Take a stage snapshot commit of the workspace (including untracked files).
    pub(crate) async fn snapshot_workspace(
        &self,
        workspace_id: &str,
        message: Option<&str>,
        auto: bool,
    ) -> Result<Value, LayerfsError> {
        self.require_available().await?;
        let _guard = self.0.lock.lock().await;
        let mut ledger = Ledger::load(&self.0.ledger_path)?;

        let ws = self
            .ensure_mounted_locked(&mut ledger, workspace_id)
            .await?;
        let status = self.0.cli.workspace_status(&ws.layerfs_workspace).await?;
        let msg = message
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .unwrap_or("stage snapshot");
        let out = self
            .0
            .cli
            .workspace_commit(&ws.layerfs_workspace, msg)
            .await?;

        let snap_seq = ledger.next_id();
        let snap_id = format!("snap-{snap_seq}");
        let now = now_ms();
        let record = SnapshotRecord {
            id: snap_id.clone(),
            commit: out.commit.clone(),
            branch: ws.branch.clone(),
            message: msg.to_owned(),
            auto,
            created_at: now,
        };
        if let Some(ws_mut) = ledger.find_workspace_mut(&ws.id) {
            ws_mut.last_commit = out.commit.clone();
            ws_mut.updated_at = now;
            ws_mut.snapshots.push(record);
        }
        ledger.save(&self.0.ledger_path)?;

        Ok(json!({
            "workspace_id": ws.id,
            "snapshot_id": snap_id,
            "commit": out.commit,
            "unchanged": out.unchanged,
            "branch": ws.branch,
            "message": msg,
            "changes_count": status.changes_count,
        }))
    }

    /// Restore (roll back) a workspace to a prior snapshot commit, or discard uncommitted dirty changes.
    ///
    /// Preserves the exact same `mount_path` so bound Code Agent sessions continue seamlessly.
    pub(crate) async fn restore_workspace(
        &self,
        workspace_id: &str,
        target: Option<&str>,
    ) -> Result<Value, LayerfsError> {
        self.require_available().await?;
        let _guard = self.0.lock.lock().await;
        let mut ledger = Ledger::load(&self.0.ledger_path)?;

        let target_id = ledger
            .find_workspace(workspace_id)
            .ok_or_else(|| LayerfsError::Invalid(format!("未找到工作区：{workspace_id}")))?
            .id
            .clone();
        self.require_not_busy(&target_id, "restore")?;
        if cfg!(windows) {
            return Err(LayerfsError::Invalid(
                "Windows 原生 LayerFS 请用 fork + at 从快照开启独立工作区，原会话不变。".into(),
            ));
        }

        let ws = self.ensure_mounted_locked(&mut ledger, &target_id).await?;
        let project = ledger
            .find_project(&ws.project_id)
            .ok_or_else(|| LayerfsError::Invalid(format!("未找到项目：{}", ws.project_id)))?
            .clone();

        let status = self.0.cli.workspace_status(&ws.layerfs_workspace).await?;
        let previous_commit = ws.last_commit.clone();

        let (new_branch, restored_commit, safety_commit) = if let Some(target_ref) = target {
            let (source_branch, target_commit) = resolve_snapshot_target(&ws, target_ref)?;
            // Preserve dirty edits in a safety commit on the old branch before switching branches.
            let safety_commit = if status.has_changes {
                let out = self
                    .0
                    .cli
                    .workspace_commit(&ws.layerfs_workspace, "safety checkpoint before restore")
                    .await?;
                Some(out.commit)
            } else {
                None
            };
            let seq = ledger.next_id();
            let next_branch = format!("{}-r{seq}", ws.mount_name);
            let forked_commit = self
                .0
                .cli
                .branch_fork(
                    &project.layerfs_project,
                    &next_branch,
                    &source_branch,
                    Some(&target_commit),
                )
                .await?;
            self.0
                .cli
                .workspace_unmount(&ws.layerfs_workspace, true, false)
                .await?;
            let mounted = self
                .0
                .cli
                .workspace_mount(
                    &project.layerfs_project,
                    &next_branch,
                    &ws.mount_path,
                    &ws.mount_name,
                )
                .await?;
            let final_commit = if mounted.commit.is_empty() {
                forked_commit
            } else {
                mounted.commit
            };
            (next_branch, final_commit, safety_commit)
        } else {
            // Discard uncommitted dirty changes (including untracked files) back to current HEAD.
            self.0
                .cli
                .workspace_unmount(&ws.layerfs_workspace, true, false)
                .await?;
            let mounted = self
                .0
                .cli
                .workspace_mount(
                    &project.layerfs_project,
                    &ws.branch,
                    &ws.mount_path,
                    &ws.mount_name,
                )
                .await?;
            let commit = if mounted.commit.is_empty() {
                ws.last_commit.clone()
            } else {
                mounted.commit
            };
            (ws.branch.clone(), commit, None)
        };

        let now = now_ms();
        let safety_snap_id = safety_commit
            .as_ref()
            .map(|_| format!("snap-{}", ledger.next_id()));
        if let Some(ws_mut) = ledger.find_workspace_mut(&ws.id) {
            if let (Some(sid), Some(sc)) = (safety_snap_id.clone(), safety_commit.clone()) {
                ws_mut.snapshots.push(SnapshotRecord {
                    id: sid,
                    commit: sc,
                    branch: ws.branch.clone(),
                    message: "safety checkpoint before restore".into(),
                    auto: true,
                    created_at: now,
                });
            }
            ws_mut.branch = new_branch.clone();
            ws_mut.last_commit = restored_commit.clone();
            ws_mut.updated_at = now;
        }
        ledger.save(&self.0.ledger_path)?;

        Ok(json!({
            "workspace_id": ws.id,
            "branch": new_branch,
            "mount_path": ws.mount_path,
            "restored_commit": restored_commit,
            "previous_commit": previous_commit,
            "safety_snapshot_id": safety_snap_id,
            "safety_commit": safety_commit,
            "discarded_dirty": status.has_changes && target.is_none(),
        }))
    }

    /// Inspect changes in a workspace vs its fork `base_commit`, plus live conflict preview.
    pub(crate) async fn diff_workspace(
        &self,
        workspace_id: &str,
        include_patch: bool,
        include_ignored: bool,
    ) -> Result<Value, LayerfsError> {
        self.require_available().await?;
        let _guard = self.0.lock.lock().await;
        let mut ledger = Ledger::load(&self.0.ledger_path)?;

        let ws = self
            .ensure_mounted_locked(&mut ledger, workspace_id)
            .await?;
        let project = ledger
            .find_project(&ws.project_id)
            .ok_or_else(|| LayerfsError::Invalid(format!("未找到项目：{}", ws.project_id)))?
            .clone();

        let status = self.0.cli.workspace_status(&ws.layerfs_workspace).await?;
        let head_commit = if status.has_changes {
            let out = self
                .0
                .cli
                .workspace_commit(&ws.layerfs_workspace, "auto-checkpoint before diff")
                .await?;
            if let Some(ws_mut) = ledger.find_workspace_mut(&ws.id) {
                ws_mut.last_commit = out.commit.clone();
                ws_mut.updated_at = now_ms();
            }
            ledger.save(&self.0.ledger_path)?;
            out.commit
        } else {
            ws.last_commit.clone()
        };

        let raw_diff = if head_commit == ws.base_commit {
            Vec::new()
        } else {
            self.0
                .cli
                .commit_diff(
                    &project.layerfs_project,
                    &head_commit,
                    &ws.base_commit,
                    include_patch,
                )
                .await?
        };

        let (deliverable, ignored_paths, blocked_security) = classify_diff_items(
            &project,
            Some(&ws.mount_path),
            &raw_diff,
            &self.0.local_policy.paths,
            None,
            include_ignored,
        );

        let export_dir =
            self.0
                .config
                .mount_root
                .join(format!(".diff-export-{}-{}", ws.id, now_ms()));
        let _export_guard = TempDirGuard(export_dir.clone());
        let plan = prepare_delivery_plan(
            &self.0.cli,
            &project,
            &ws.branch,
            Some(&ws.mount_path),
            &head_commit,
            &raw_diff,
            &export_dir,
            &self.0.local_policy.paths,
            None,
            include_ignored,
        )
        .await?;
        drop(_export_guard);

        Ok(json!({
            "workspace_id": ws.id,
            "project_id": project.id,
            "source_root": project.source_root,
            "base_commit": ws.base_commit,
            "head_commit": head_commit,
            "flushed_uncommitted": status.has_changes,
            "deliverable_changes": deliverable,
            "ignored_paths": ignored_paths,
            "blocked_security": blocked_security,
            "conflicts": plan.conflicts,
        }))
    }

    /// Safely deliver selected workspace changes back to `source_root`.
    pub(crate) async fn deliver_workspace(
        &self,
        run: &RunContext,
        workspace_id: &str,
        dry_run: bool,
        selected_paths: Option<&[String]>,
        include_ignored: bool,
        message: Option<&str>,
    ) -> Result<Value, LayerfsError> {
        self.require_available().await?;
        let _guard = self.0.lock.lock().await;
        let mut ledger = Ledger::load(&self.0.ledger_path)?;

        let target_id = ledger
            .find_workspace(workspace_id)
            .ok_or_else(|| LayerfsError::Invalid(format!("未找到工作区：{workspace_id}")))?
            .id
            .clone();
        self.require_not_busy(&target_id, "deliver")?;

        let ws = self.ensure_mounted_locked(&mut ledger, &target_id).await?;
        let project = ledger
            .find_project(&ws.project_id)
            .ok_or_else(|| LayerfsError::Invalid(format!("未找到项目：{}", ws.project_id)))?
            .clone();

        // Always commit uncommitted writes before exporting/delivering (macOS NFS durability).
        let status = self.0.cli.workspace_status(&ws.layerfs_workspace).await?;
        let delivery_commit = if status.has_changes {
            let msg = message
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .unwrap_or("delivery snapshot");
            let out = self
                .0
                .cli
                .workspace_commit(&ws.layerfs_workspace, msg)
                .await?;
            let now = now_ms();
            let snap_id = format!("snap-{}", ledger.next_id());
            if let Some(ws_mut) = ledger.find_workspace_mut(&ws.id) {
                ws_mut.last_commit = out.commit.clone();
                ws_mut.updated_at = now;
                ws_mut.snapshots.push(SnapshotRecord {
                    id: snap_id,
                    commit: out.commit.clone(),
                    branch: ws.branch.clone(),
                    message: msg.to_owned(),
                    auto: false,
                    created_at: now,
                });
            }
            ledger.save(&self.0.ledger_path)?;
            out.commit
        } else {
            ws.last_commit.clone()
        };

        let raw_diff = if delivery_commit == ws.base_commit {
            Vec::new()
        } else {
            self.0
                .cli
                .commit_diff(
                    &project.layerfs_project,
                    &delivery_commit,
                    &ws.base_commit,
                    false,
                )
                .await?
        };

        let export_dir =
            self.0
                .config
                .mount_root
                .join(format!(".deliver-export-{}-{}", ws.id, now_ms()));
        let _export_guard = TempDirGuard(export_dir.clone());

        let plan = prepare_delivery_plan(
            &self.0.cli,
            &project,
            &ws.branch,
            Some(&ws.mount_path),
            &delivery_commit,
            &raw_diff,
            &export_dir,
            &self.0.local_policy.paths,
            selected_paths,
            include_ignored,
        )
        .await?;

        let planned_summary: Vec<Value> = plan
            .ops
            .iter()
            .map(|op| json!({"path": op.rel_path(), "change": op.kind_label()}))
            .collect();

        if !plan.conflicts.is_empty() {
            return Ok(json!({
                "status": "conflict",
                "workspace_id": ws.id,
                "source_root": project.source_root,
                "delivery_commit": delivery_commit,
                "conflicts": plan.conflicts,
                "planned": planned_summary,
                "skipped_identical": plan.skipped_identical,
                "ignored_count": plan.ignored_paths.len(),
                "blocked_security": plan.blocked_security,
                "guidance": "检测到源目录存在并发修改或冲突，未向源目录写入任何文件。请先检查冲突路径，或仅使用 paths 参数选择无冲突文件交付。",
            }));
        }

        if plan.ops.is_empty() {
            return Ok(json!({
                "status": "nothing_to_deliver",
                "workspace_id": ws.id,
                "source_root": project.source_root,
                "delivery_commit": delivery_commit,
                "skipped_identical": plan.skipped_identical,
                "ignored_count": plan.ignored_paths.len(),
                "blocked_security": plan.blocked_security,
            }));
        }

        if dry_run {
            return Ok(json!({
                "status": "dry_run",
                "workspace_id": ws.id,
                "source_root": project.source_root,
                "delivery_commit": delivery_commit,
                "planned": planned_summary,
                "skipped_identical": plan.skipped_identical,
                "ignored_count": plan.ignored_paths.len(),
                "blocked_security": plan.blocked_security,
            }));
        }

        // Enforce Cortana's existing approval policy before writing to `source_root`.
        let approval_list: Vec<(String, String)> = plan
            .ops
            .iter()
            .map(|op| (op.rel_path().to_owned(), op.kind_label().to_owned()))
            .collect();
        self.0
            .owners
            .confirm_layerfs_delivery(
                run,
                &self.0.local_policy,
                &project.source_root,
                &ws.id,
                &delivery_commit,
                &approval_list,
            )
            .await
            .map_err(LayerfsError::Invalid)?;

        // Persist backup & delivery journal before mutating `source_root`.
        let tx_seq = ledger.next_id();
        let tx_id = format!("tx-{tx_seq}-{}", now_ms());
        let backup_dir = self.0.backup_root.join(&tx_id);
        let pending = create_delivery_backup(
            &tx_id,
            &ws.id,
            &project.source_root,
            &delivery_commit,
            &backup_dir,
            &plan.ops,
        )?;
        ledger.pending_deliveries.push(pending.clone());
        ledger.save(&self.0.ledger_path)?;

        let apply_res = apply_delivery_ops(
            &project.source_root,
            &plan.ops,
            &self.0.local_policy.paths,
            &pending,
        );
        // Remove pending transaction record (rolled back on error, or completed on success).
        ledger.pending_deliveries.retain(|p| p.tx_id != tx_id);
        if let Err(err) = apply_res {
            ledger.save(&self.0.ledger_path)?;
            return Err(err);
        }

        let _ = fs::remove_dir_all(&backup_dir);
        let all_deliverable_count = classify_diff_items(
            &project,
            Some(&ws.mount_path),
            &raw_diff,
            &self.0.local_policy.paths,
            None,
            include_ignored,
        )
        .0
        .len();
        let selected_deliverable_count = classify_diff_items(
            &project,
            Some(&ws.mount_path),
            &raw_diff,
            &self.0.local_policy.paths,
            selected_paths,
            include_ignored,
        )
        .0
        .len();
        let full_delivery =
            selected_paths.is_none() || selected_deliverable_count >= all_deliverable_count;

        let now = now_ms();
        // `source_root` now contains delivered edits, so mark this project superseded for future
        // *new* sessions without touching any existing workspaces/branches on the old project.
        if let Some(proj_mut) = ledger.find_project_mut(&project.id) {
            proj_mut.superseded = true;
        }
        if let Some(ws_mut) = ledger.find_workspace_mut(&ws.id) {
            if full_delivery {
                ws_mut.state = WorkspaceState::Delivered;
                ws_mut.delivered_commit = Some(delivery_commit.clone());
            }
            ws_mut.updated_at = now;
        }
        ledger.save(&self.0.ledger_path)?;

        Ok(json!({
            "status": "delivered",
            "workspace_id": ws.id,
            "source_root": project.source_root,
            "delivery_commit": delivery_commit,
            "partial_delivery": !full_delivery,
            "applied": planned_summary,
            "skipped_identical": plan.skipped_identical,
            "ignored_count": plan.ignored_paths.len(),
            "blocked_security": plan.blocked_security,
        }))
    }

    /// Reconcile and recover mounts + interrupted delivery transactions after crash or restart.
    pub(crate) async fn recover(
        &self,
        workspace_filter: Option<&str>,
    ) -> Result<Value, LayerfsError> {
        self.require_available().await?;
        let _guard = self.0.lock.lock().await;
        let mut ledger = Ledger::load(&self.0.ledger_path)?;

        let mut rolled_back_deliveries = Vec::new();
        let mut preserved_third_party = Vec::new();
        let mut errors = Vec::new();

        // 1. Roll back any interrupted delivery transactions left on disk after a crash.
        let pending_list = std::mem::take(&mut ledger.pending_deliveries);
        let mut remaining_pending = Vec::new();
        for pending in pending_list {
            match rollback_pending_delivery(&pending) {
                Ok(report) => {
                    if !report.preserved_third_party.is_empty() {
                        preserved_third_party.push(json!({
                            "tx_id": pending.tx_id,
                            "paths": report.preserved_third_party,
                            "backup_dir": pending.backup_dir,
                        }));
                    }
                    rolled_back_deliveries.push(pending.tx_id);
                }
                Err(err) => {
                    errors.push(format!("回滚中断交付 {} 失败：{err}", pending.tx_id));
                    remaining_pending.push(pending);
                }
            }
        }
        ledger.pending_deliveries = remaining_pending;
        ledger.save(&self.0.ledger_path)?;

        // 2. Verify and re-mount any lost active workspaces at their exact original `mount_path`,
        //    never disturbing workspaces currently running a Code Agent turn.
        let target_ids: Vec<String> = ledger
            .workspaces
            .iter()
            .filter(|w| w.state != WorkspaceState::Archived)
            .filter(|w| {
                workspace_filter
                    .is_none_or(|f| w.id == f || w.mount_name == f || w.layerfs_workspace == f)
            })
            .map(|w| w.id.clone())
            .collect();

        let mut recovered = Vec::new();
        let mut already_healthy = Vec::new();
        let mut skipped_busy = Vec::new();
        for ws_id in target_ids {
            if self.is_busy(&ws_id) {
                skipped_busy.push(ws_id);
                continue;
            }
            match self.check_or_remount_locked(&mut ledger, &ws_id).await {
                Ok((ws, was_remounted)) => {
                    if was_remounted {
                        recovered.push(json!({
                            "workspace_id": ws.id,
                            "branch": ws.branch,
                            "mount_path": ws.mount_path,
                            "commit": ws.last_commit,
                        }));
                    } else {
                        already_healthy.push(ws.id);
                    }
                }
                Err(err) => errors.push(format!("工作区 {ws_id} 恢复失败：{err}")),
            }
        }

        Ok(json!({
            "recovered": recovered,
            "already_healthy": already_healthy,
            "skipped_busy": skipped_busy,
            "rolled_back_deliveries": rolled_back_deliveries,
            "preserved_third_party": preserved_third_party,
            "errors": errors,
        }))
    }

    /// Unmount and reclaim one workspace, sibling workspaces, or an entire LayerFS project.
    pub(crate) async fn cleanup(
        &self,
        workspace_id: Option<&str>,
        project_id: Option<&str>,
        keep_workspace: Option<&str>,
        discard: bool,
        delete_project: bool,
    ) -> Result<Value, LayerfsError> {
        self.require_available().await?;
        let _guard = self.0.lock.lock().await;
        let mut ledger = Ledger::load(&self.0.ledger_path)?;

        let single_target = workspace_id.is_some();
        let target_ws_ids: Vec<String> = if let Some(ws_id) = workspace_id {
            let ws = ledger
                .find_workspace(ws_id)
                .ok_or_else(|| LayerfsError::Invalid(format!("未找到工作区：{ws_id}")))?;
            vec![ws.id.clone()]
        } else if let Some(proj_id) = project_id {
            let proj = ledger
                .find_project(proj_id)
                .ok_or_else(|| LayerfsError::Invalid(format!("未找到项目：{proj_id}")))?;
            let pid = proj.id.clone();
            ledger
                .workspaces
                .iter()
                .filter(|w| w.project_id == pid && w.state != WorkspaceState::Archived)
                .filter(|w| {
                    keep_workspace.is_none_or(|keep| {
                        w.id != keep && w.mount_name != keep && w.layerfs_workspace != keep
                    })
                })
                .map(|w| w.id.clone())
                .collect()
        } else {
            return Err(LayerfsError::Invalid(
                "cleanup 操作需要提供 `workspace` 或 `project`。".into(),
            ));
        };

        let mut unmounted = Vec::new();
        let mut deleted_branches = Vec::new();
        let mut skipped = Vec::new();

        for ws_id in target_ws_ids {
            let Some(ws) = ledger.find_workspace(&ws_id).cloned() else {
                continue;
            };
            let Some(project) = ledger.find_project(&ws.project_id).cloned() else {
                continue;
            };
            if ws.state == WorkspaceState::Archived {
                continue;
            }
            if self.is_busy(&ws.id) {
                if single_target {
                    return Err(LayerfsError::Invalid(format!(
                        "工作区 `{}` 正在运行 Code Agent，禁止执行 `cleanup`。请等待当前会话结束后再清理。",
                        ws.id
                    )));
                }
                skipped.push(json!({
                    "workspace_id": ws.id,
                    "reason": "工作区正在运行 Code Agent，已跳过清理。",
                }));
                continue;
            }

            if !discard {
                if let Ok(status) = self.0.cli.workspace_status(&ws.layerfs_workspace).await
                    && status.has_changes
                {
                    skipped.push(json!({
                        "workspace_id": ws.id,
                        "reason": "存在未提交改动；如需放弃请传 discard=true，或先 snapshot/deliver。",
                    }));
                    continue;
                }
                if self.has_undelivered_committed_work(&project, &ws).await {
                    skipped.push(json!({
                        "workspace_id": ws.id,
                        "reason": "存在未交付的已提交改动（含自动检查点）；为防丢失工作已跳过清理，请先 deliver 交付或传 discard=true 确认放弃。",
                    }));
                    continue;
                }
            }

            if let Err(err) = self
                .0
                .cli
                .workspace_unmount(&ws.layerfs_workspace, discard, false)
                .await
            {
                if err.cli_code() == Some("Dirty") {
                    skipped.push(json!({
                        "workspace_id": ws.id,
                        "reason": "存在未提交改动；如需放弃请传 discard=true，或先 snapshot/deliver。",
                    }));
                    continue;
                }
                return Err(err);
            }
            // The Windows UNC is owned by LayerFS. Never unlink it.
            #[cfg(not(windows))]
            let _ = fs::remove_dir(&ws.mount_path);
            unmounted.push(ws.id.clone());

            // Remove workspace branch if it is not the project's shared baseline or main.
            let is_baseline = project.baseline_branch.as_deref() == Some(ws.branch.as_str());
            if !cfg!(windows)
                && ws.branch != "main"
                && !is_baseline
                && self
                    .0
                    .cli
                    .branch_remove(&project.layerfs_project, &ws.branch)
                    .await
                    .is_ok()
            {
                deleted_branches.push(ws.branch.clone());
            }

            if let Some(ws_mut) = ledger.find_workspace_mut(&ws.id) {
                ws_mut.state = WorkspaceState::Archived;
                ws_mut.updated_at = now_ms();
            }
        }

        let mut deleted_projects = Vec::new();
        if delete_project && cfg!(windows) {
            skipped
                .push(json!({"reason": "Windows 原生 CLI 暂不支持删除项目，已保留分支与存储。"}));
        } else if delete_project {
            let proj_ref = project_id.or_else(|| {
                workspace_id
                    .and_then(|wid| ledger.find_workspace(wid))
                    .map(|w| w.project_id.as_str())
            });
            if let Some(pref) = proj_ref
                && let Some(project) = ledger.find_project(pref).cloned()
            {
                let has_live_ws = ledger
                    .workspaces
                    .iter()
                    .any(|w| w.project_id == project.id && w.state != WorkspaceState::Archived);
                if has_live_ws {
                    skipped.push(json!({
                        "project_id": project.id,
                        "reason": "项目仍有未清理的活动工作区，跳过删除项目。",
                    }));
                } else {
                    self.0.cli.project_delete(&project.layerfs_project).await?;
                    ledger.projects.retain(|p| p.id != project.id);
                    deleted_projects.push(project.id);
                }
            }
        }

        ledger.save(&self.0.ledger_path)?;

        // Best-effort compaction to reclaim dead store bytes after retiring projects/branches.
        let freed_bytes = if !deleted_projects.is_empty() || !deleted_branches.is_empty() {
            self.0.cli.store_compact().await.ok()
        } else {
            None
        };

        Ok(json!({
            "unmounted": unmounted,
            "deleted_branches": deleted_branches,
            "deleted_projects": deleted_projects,
            "freed_bytes": freed_bytes,
            "skipped": skipped,
        }))
    }

    /// Resolve or auto-provision a mounted LayerFS workspace for a new Code Agent session.
    ///
    /// Never falls back to writing directly in the original source directory when LayerFS fails.
    pub(crate) async fn prepare_new_session(
        &self,
        raw_cwd: &Path,
        title: Option<&str>,
    ) -> Result<(String, PathBuf), LayerfsError> {
        self.require_available().await?;
        let _guard = self.0.lock.lock().await;
        let mut ledger = Ledger::load(&self.0.ledger_path)?;

        // Check if `raw_cwd` is already inside a managed LayerFS workspace mount.
        let normalized = fs::canonicalize(raw_cwd).unwrap_or_else(|_| raw_cwd.to_path_buf());
        if let Some(existing) = ledger
            .find_workspace_by_path(raw_cwd)
            .or_else(|| ledger.find_workspace_by_path(&normalized))
            .cloned()
        {
            if existing.state == WorkspaceState::Archived {
                return Err(LayerfsError::Invalid(format!(
                    "目标目录位于已归档/销毁的 LayerFS 工作区 {} 中，无法启动会话。",
                    existing.id
                )));
            }
            let ws = self
                .ensure_mounted_locked(&mut ledger, &existing.id)
                .await?;
            // Preserve subdirectory if the caller pointed inside the mount.
            let effective = if under(&normalized, &ws.mount_path) {
                normalized
            } else if under(raw_cwd, &ws.mount_path) {
                raw_cwd.to_path_buf()
            } else {
                ws.mount_path.clone()
            };
            return Ok((ws.id, effective));
        }

        // Otherwise auto-provision a LayerFS workspace for this source directory (reusing baseline if present).
        drop(_guard);
        let created = self
            .create_workspace(raw_cwd, title, true, false, false)
            .await?;
        let ws_id = created["workspace_id"]
            .as_str()
            .ok_or_else(|| LayerfsError::Parse("create_workspace missing workspace_id".into()))?
            .to_owned();
        let mount_path =
            PathBuf::from(created["mount_path"].as_str().ok_or_else(|| {
                LayerfsError::Parse("create_workspace missing mount_path".into())
            })?);
        Ok((ws_id, mount_path))
    }

    /// Verify and recover the LayerFS workspace bound to an existing Code Agent session on resume.
    ///
    /// Refuses explicitly if the session is unbound (pre-LayerFS) or its workspace was destroyed —
    /// never silently falling back to the original directory.
    pub(crate) async fn prepare_resume_session(
        &self,
        agent: CodeAgentId,
        session_id: &str,
        recorded_cwd: Option<&Path>,
    ) -> Result<String, LayerfsError> {
        self.require_available().await?;
        let _guard = self.0.lock.lock().await;
        let mut ledger = Ledger::load(&self.0.ledger_path)?;

        let found = ledger
            .find_workspace_for_session(agent, session_id)
            .cloned()
            .or_else(|| {
                let cwd = recorded_cwd?;
                let ws = ledger.find_workspace_by_path(cwd).cloned()?;
                // Crash-recovery backfill when the process exited before `after_tool_call`.
                ledger.bind_session(&ws.id, agent, session_id);
                let _ = ledger.save(&self.0.ledger_path);
                Some(ws)
            });

        let Some(ws) = found else {
            return Err(LayerfsError::Invalid(format!(
                "当前已启用 LayerFS 工作区隔离，但会话 `{session_id}` 未绑定任何受管 LayerFS 工作区（可能创建于启用 LayerFS 之前）。为避免静默退回原目录写入，已阻止续接；请使用 layerfs_workspace 创建新工作区并开启新会话，或关闭 LayerFS 后再续接旧会话。"
            )));
        };

        if ws.state == WorkspaceState::Archived {
            return Err(LayerfsError::Invalid(format!(
                "会话 `{session_id}` 绑定的 LayerFS 工作区 `{}` 已被清理归档，无法继续。为避免静默退回原目录写入，已阻止本次续接；请开启新工作区或新会话。",
                ws.id
            )));
        }

        let mounted = self.ensure_mounted_locked(&mut ledger, &ws.id).await?;
        Ok(mounted.id)
    }

    /// Return true if `ws` has committed changes beyond `base_commit` that have not been fully
    /// delivered to `source_root` (excluding workspaces sitting solely at the project's shared
    /// prepared baseline).
    async fn has_undelivered_committed_work(
        &self,
        project: &ProjectRecord,
        ws: &WorkspaceRecord,
    ) -> bool {
        if ws.last_commit == ws.base_commit {
            return false;
        }
        if ws.delivered_commit.as_deref() == Some(ws.last_commit.as_str()) {
            return false;
        }
        if project.baseline_commit.as_deref() == Some(ws.last_commit.as_str()) {
            return false;
        }
        match self
            .0
            .cli
            .commit_diff(
                &project.layerfs_project,
                &ws.last_commit,
                &ws.base_commit,
                false,
            )
            .await
        {
            Ok(items) => items.iter().any(|item| {
                let rel = item.path.trim_matches('/');
                item.entry_type != "dir"
                    && !rel.is_empty()
                    && !rel.split('/').any(|comp| comp == ".git")
            }),
            // Fail safe: if diff cannot be inspected, assume undelivered work exists.
            Err(_) => true,
        }
    }

    /// Record session binding and take a durability checkpoint after a Code Agent turn.
    pub(crate) async fn finish_code_agent_turn(
        &self,
        workspace_id: &str,
        agent: CodeAgentId,
        session_id: Option<&str>,
    ) -> Result<(), LayerfsError> {
        let _guard = self.0.lock.lock().await;
        let mut ledger = Ledger::load(&self.0.ledger_path)?;
        if let Some(sid) = session_id.filter(|s| !s.is_empty())
            && ledger.bind_session(workspace_id, agent, sid)
        {
            ledger.save(&self.0.ledger_path)?;
        }
        if let Some(ws) = ledger.find_workspace(workspace_id).cloned()
            && ws.state != WorkspaceState::Archived
            && self
                .0
                .cli
                .workspace_status(&ws.layerfs_workspace)
                .await?
                .has_changes
        {
            let msg = format!("auto-checkpoint after {} turn", agent.spec().tool);
            let out = self
                .0
                .cli
                .workspace_commit(&ws.layerfs_workspace, &msg)
                .await?;
            let snap_id = format!("snap-{}", ledger.next_id());
            let now = now_ms();
            if let Some(ws_mut) = ledger.find_workspace_mut(&ws.id) {
                ws_mut.last_commit = out.commit.clone();
                ws_mut.updated_at = now;
                ws_mut.snapshots.push(SnapshotRecord {
                    id: snap_id,
                    commit: out.commit,
                    branch: ws.branch,
                    message: msg,
                    auto: true,
                    created_at: now,
                });
                ledger.save(&self.0.ledger_path)?;
            }
        }
        Ok(())
    }

    async fn fork_and_mount_locked(
        &self,
        ledger: &mut Ledger,
        project: &ProjectRecord,
        from_branch: &str,
        from_commit: Option<&str>,
        name: Option<&str>,
    ) -> Result<WorkspaceRecord, LayerfsError> {
        let seq = ledger.next_id();
        let slug = Self::sanitize_slug(name, "work");
        let ws_id = format!("ws-{seq}");
        let mount_name = format!("{slug}-{seq}");
        let branch = format!("b-{slug}-{seq}");
        let mount_path = self.0.config.mount_root.join(&ws_id);

        #[cfg(not(windows))]
        if mount_path.exists() {
            // Ensure mount directory is clean and empty before mounting.
            let _ = fs::remove_dir(&mount_path);
        }
        #[cfg(not(windows))]
        fs::create_dir_all(&mount_path)?;

        let forked_commit = self
            .0
            .cli
            .branch_fork(&project.layerfs_project, &branch, from_branch, from_commit)
            .await?;

        let mounted = match self
            .0
            .cli
            .workspace_mount(&project.layerfs_project, &branch, &mount_path, &mount_name)
            .await
        {
            Ok(out) => out,
            Err(err) => {
                #[cfg(not(windows))]
                let _ = self
                    .0
                    .cli
                    .branch_remove(&project.layerfs_project, &branch)
                    .await;
                #[cfg(not(windows))]
                let _ = fs::remove_dir(&mount_path);
                return Err(err);
            }
        };

        let commit = if mounted.commit.is_empty() {
            forked_commit
        } else {
            mounted.commit
        };
        let now = now_ms();
        let record = WorkspaceRecord {
            id: ws_id,
            project_id: project.id.clone(),
            mount_name,
            layerfs_workspace: mounted.workspace,
            branch,
            mount_path: mounted.path,
            base_commit: commit.clone(),
            last_commit: commit,
            title: name.map(str::to_owned),
            state: WorkspaceState::Active,
            delivered_commit: None,
            created_at: now,
            updated_at: now,
            snapshots: Vec::new(),
            sessions: Vec::new(),
        };
        ledger.workspaces.push(record.clone());
        ledger.save(&self.0.ledger_path)?;
        Ok(record)
    }

    async fn ensure_mounted_locked(
        &self,
        ledger: &mut Ledger,
        workspace_id: &str,
    ) -> Result<WorkspaceRecord, LayerfsError> {
        let (ws, _) = self.check_or_remount_locked(ledger, workspace_id).await?;
        Ok(ws)
    }

    #[cfg(windows)]
    async fn check_or_remount_locked(
        &self,
        ledger: &mut Ledger,
        workspace_id: &str,
    ) -> Result<(WorkspaceRecord, bool), LayerfsError> {
        let ws = ledger
            .find_workspace(workspace_id)
            .cloned()
            .ok_or_else(|| LayerfsError::Invalid("工作区不存在".into()))?;
        if ws.state == WorkspaceState::Archived {
            return Err(LayerfsError::Invalid("工作区已归档".into()));
        }
        let live = self.0.cli.workspace_status(&ws.layerfs_workspace).await?;
        if !self
            .0
            .cli
            .matches_endpoint(&ws.layerfs_workspace, &ws.mount_path, &ws.branch)?
            || live.commit.as_ref() != Some(&ws.last_commit)
            || !self.0.cli.workspace_doctor(&ws.layerfs_workspace).await?.ok
        {
            return Err(LayerfsError::Invalid("Windows LayerFS 工作目录或版本不匹配。请从已确认的快照 fork 新工作区，原会话不会改用其他目录。".into()));
        }
        Ok((ws, false))
    }

    #[cfg(not(windows))]
    /// Check mount health; if the mount was dropped (e.g. crash/reboot/daemon exit),
    /// remount the workspace branch at the EXACT same `mount_path` without losing committed work.
    async fn check_or_remount_locked(
        &self,
        ledger: &mut Ledger,
        workspace_id: &str,
    ) -> Result<(WorkspaceRecord, bool), LayerfsError> {
        let ws = ledger
            .find_workspace(workspace_id)
            .ok_or_else(|| LayerfsError::Invalid(format!("未找到工作区：{workspace_id}")))?
            .clone();
        if ws.state == WorkspaceState::Archived {
            return Err(LayerfsError::Invalid(format!(
                "工作区 `{}` 已被清理归档，无法使用。",
                ws.id
            )));
        }
        let project = ledger
            .find_project(&ws.project_id)
            .ok_or_else(|| LayerfsError::Invalid(format!("未找到项目：{}", ws.project_id)))?
            .clone();

        let status = self
            .0
            .cli
            .workspace_status(&ws.layerfs_workspace)
            .await
            .ok();
        let status_ok = status.is_some();
        let doctor_ok = self
            .0
            .cli
            .workspace_doctor(&ws.layerfs_workspace)
            .await
            .is_ok_and(|d| d.ok);
        let dir_ok = ws.mount_path.is_dir() && fs::read_dir(&ws.mount_path).is_ok();
        if status_ok && doctor_ok && dir_ok {
            return Ok((ws, false));
        }

        // Best-effort safety commit before unmounting a degraded mount so dirty work is preserved.
        if status.as_ref().is_some_and(|s| s.has_changes)
            && let Ok(out) = self
                .0
                .cli
                .workspace_commit(&ws.layerfs_workspace, "auto-checkpoint before remount")
                .await
            && let Some(ws_mut) = ledger.find_workspace_mut(&ws.id)
        {
            ws_mut.last_commit = out.commit;
            ws_mut.updated_at = now_ms();
        }

        // Stale or detached mount: detach cleanly and remount the branch at the exact same path.
        let _ = self
            .0
            .cli
            .workspace_unmount(&ws.layerfs_workspace, true, true)
            .await;
        if ws.mount_path.exists() {
            // Remove leftover empty directory if needed; fail safely if non-empty unexpected files exist.
            if fs::read_dir(&ws.mount_path)
                .map(|mut it| it.next().is_some())
                .unwrap_or(false)
            {
                return Err(LayerfsError::Invalid(format!(
                    "无法恢复挂载点 {}：目录非空且未处于 LayerFS 挂载状态，请人工检查避免覆盖文件。",
                    ws.mount_path.display()
                )));
            }
        } else {
            fs::create_dir_all(&ws.mount_path)?;
        }

        let mounted = self
            .0
            .cli
            .workspace_mount(
                &project.layerfs_project,
                &ws.branch,
                &ws.mount_path,
                &ws.mount_name,
            )
            .await?;

        let head = if mounted.commit.is_empty() {
            self.0
                .cli
                .branch_get(&project.layerfs_project, &ws.branch)
                .await
                .unwrap_or_else(|_| ws.last_commit.clone())
        } else {
            mounted.commit
        };

        let now = now_ms();
        if let Some(ws_mut) = ledger.find_workspace_mut(&ws.id) {
            ws_mut.layerfs_workspace = mounted.workspace.clone();
            ws_mut.mount_path = mounted.path.clone();
            ws_mut.last_commit = head.clone();
            ws_mut.updated_at = now;
        }
        ledger.save(&self.0.ledger_path)?;
        let updated = ledger.find_workspace(&ws.id).cloned().unwrap_or(ws);
        Ok((updated, true))
    }
}

fn find_ws_any_path<'a>(ledger: &'a Ledger, cwd: &Path) -> Option<&'a WorkspaceRecord> {
    if let Some(ws) = ledger.find_workspace_by_path(cwd) {
        return Some(ws);
    }
    let norm = fs::canonicalize(cwd).unwrap_or_else(|_| normalize_lex(cwd));
    ledger.find_workspace_by_path(&norm).or_else(|| {
        ledger.workspaces.iter().rev().find(|w| {
            let wm =
                fs::canonicalize(&w.mount_path).unwrap_or_else(|_| normalize_lex(&w.mount_path));
            under(&norm, &wm)
        })
    })
}

fn normalize_lex(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn paths_related(a: &Path, b: &Path) -> bool {
    let ra = fs::canonicalize(a).unwrap_or_else(|_| normalize_lex(a));
    let rb = fs::canonicalize(b).unwrap_or_else(|_| normalize_lex(b));
    ra.starts_with(&rb) || rb.starts_with(&ra)
}

fn resolve_snapshot_target(
    ws: &WorkspaceRecord,
    target: &str,
) -> Result<(String, String), LayerfsError> {
    let target = target.trim();
    if target.is_empty() {
        return Err(LayerfsError::Invalid("快照或提交标识不能为空。".into()));
    }
    if let Some(snap) = ws
        .snapshots
        .iter()
        .rev()
        .find(|s| s.id == target || s.commit == target || s.commit.starts_with(target))
    {
        return Ok((snap.branch.clone(), snap.commit.clone()));
    }
    if ws.base_commit == target || ws.base_commit.starts_with(target) {
        return Ok((ws.branch.clone(), ws.base_commit.clone()));
    }
    if ws.last_commit == target || ws.last_commit.starts_with(target) {
        return Ok((ws.branch.clone(), ws.last_commit.clone()));
    }
    Ok((ws.branch.clone(), target.to_owned()))
}

/// Derive the default LayerFS mount root strictly outside `data_dir`.
pub(crate) fn default_mount_root(data_dir: &Path, home: Option<&Path>) -> PathBuf {
    if let Some(home) = home {
        let default_data = home.join(".cortana");
        if crate::policy::same(data_dir, &default_data) {
            #[cfg(target_os = "macos")]
            return home.join("Library/Caches/Cortana/layerfs-mounts");
            #[cfg(not(target_os = "macos"))]
            return home.join(".cache/cortana/layerfs-mounts");
        }
    }
    let name = data_dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("cortana");
    match data_dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            parent.join(format!("{name}-layerfs-mounts"))
        }
        _ => std::env::temp_dir().join(format!("{name}-layerfs-mounts")),
    }
}

/// Verify that `mount_root` does not overlap `data_dir`, `config_path`, or sensitive paths.
pub(crate) fn validate_mount_root(
    mount_root: &Path,
    data_dir: &Path,
    config_path: &Path,
    paths: &LocalPaths,
) -> Result<(), String> {
    if hidden_path(mount_root) {
        return Err("code_agent.layerfs.mount_root contains invisible characters".into());
    }
    let abs = std::path::absolute(mount_root)
        .map_err(|err| format!("code_agent.layerfs.mount_root is invalid ({err})"))?;
    let abs_data = std::path::absolute(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let abs_config = std::path::absolute(config_path).unwrap_or_else(|_| config_path.to_path_buf());
    if under(&abs, &abs_data) || under(&abs_data, &abs) {
        return Err(
            "code_agent.layerfs.mount_root must be outside data_dir so mounted workspaces do not overlap protected Cortana data".into(),
        );
    }
    if under(&abs, &abs_config) || under(&abs_config, &abs) {
        return Err("code_agent.layerfs.mount_root must not overlap config.toml".into());
    }
    let resolved = fs::canonicalize(&abs).unwrap_or_else(|_| abs.clone());
    if paths.classify(&abs, &resolved) != PathClass::Normal {
        return Err(
            "code_agent.layerfs.mount_root must not point to a protected or sensitive location"
                .into(),
        );
    }
    Ok(())
}
