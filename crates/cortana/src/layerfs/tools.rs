//! `layerfs_workspace` tool exposed to Cortana when `[code_agent.layerfs].enabled = true`.

use std::{path::PathBuf, sync::Arc};

use cortana_core::{Tool, ToolError, tool};
use serde::Deserialize;
use serde_json::json;

use super::LayerfsManager;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceRequest {
    action: String,
    source: Option<PathBuf>,
    project: Option<String>,
    workspace: Option<String>,
    name: Option<String>,
    message: Option<String>,
    at: Option<String>,
    snapshot: Option<String>,
    keep_workspace: Option<String>,
    paths: Option<Vec<String>>,
    #[serde(default = "default_true")]
    from_baseline: bool,
    #[serde(default)]
    fresh_project: bool,
    #[serde(default)]
    include_ignored: bool,
    #[serde(default)]
    include_patch: bool,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    discard: bool,
    #[serde(default)]
    delete_project: bool,
}

fn default_true() -> bool {
    true
}

/// Build the `layerfs_workspace` tool bound to `manager`.
pub(crate) fn workspace_tool(manager: LayerfsManager) -> Arc<dyn Tool> {
    tool(
        "layerfs_workspace",
        if cfg!(windows) {
            "Manage LayerFS branches using private Windows NTFS checkouts. Use status, create, baseline_commit, fork, snapshot, diff, deliver, recover or cleanup. To restore a snapshot use fork with workspace and at. No in-place restore or patch text. Cleanup retains Store branches and projects. Wait for NFS shutdown before declaring a checkpoint complete. Never repeat an uncertain publication."
        } else {
            "Manage isolated LayerFS workspaces shared by Claude Code and Codex. \
         Actions: \
         `status` (check LayerFS availability, active projects/workspaces, mount health, pending deliveries); \
         `create` (import `source` directory with security & .gitignore filtering, or reuse existing project/baseline, and mount a workspace); \
         `baseline_commit` (commit prepared dependencies/build caches in `workspace` as the project's shared CoW baseline); \
         `fork` (fork a parallel isolated workspace from `project` baseline, `workspace`, or snapshot/commit `at`); \
         `snapshot` (commit `workspace` state including untracked files as a recoverable stage snapshot); \
         `restore` (roll back `workspace` to `snapshot` commit or discard uncommitted dirty edits, including untracked files, preserving mount_path); \
         `diff` (inspect deliverable changes vs fork base and preview conflicts against `source_root`); \
         `deliver` (conflict-checked, security-filtered, approval-gated atomic delivery back to `source_root`; supports `dry_run` and selective `paths`); \
         `recover` (remount lost host workspaces after crash/restart and roll back any interrupted delivery); \
         `cleanup` (unmount and reclaim `workspace`, sibling workspaces via `project` + `keep_workspace`, or entire project with `delete_project=true`)."
        },
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["action"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "status", "create", "baseline_commit", "fork",
                        "snapshot", "restore", "diff", "deliver", "recover", "cleanup"
                    ],
                    "description": "Lifecycle action to execute."
                },
                "source": {
                    "type": "string",
                    "description": "Absolute path to an existing source repository directory (required for `create`)."
                },
                "project": {
                    "type": "string",
                    "description": "Cortana project ID (e.g. `proj-1`) or LayerFS project name."
                },
                "workspace": {
                    "type": "string",
                    "description": "Cortana workspace ID (e.g. `ws-2`) or LayerFS workspace handle."
                },
                "name": {
                    "type": "string",
                    "description": "Optional short label for a newly created or forked workspace."
                },
                "message": {
                    "type": "string",
                    "description": "Commit message for `baseline_commit`, `snapshot`, or `deliver`."
                },
                "at": {
                    "type": "string",
                    "description": "Optional snapshot ID (e.g. `snap-4`) or commit hash for `fork`."
                },
                "snapshot": {
                    "type": "string",
                    "description": "Target snapshot ID or commit hash for `restore`. Omit to discard uncommitted dirty edits back to current HEAD."
                },
                "keep_workspace": {
                    "type": "string",
                    "description": "Workspace ID to keep when running `cleanup` on all other workspaces of a `project`."
                },
                "paths": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "Optional list of relative paths or directory prefixes to deliver selectively."
                },
                "from_baseline": {
                    "type": "boolean",
                    "default": true,
                    "description": "When reusing a project in `create`, fork from its prepared baseline if one exists."
                },
                "fresh_project": {
                    "type": "boolean",
                    "default": false,
                    "description": "Force importing a brand new LayerFS project snapshot of `source` in `create`."
                },
                "include_ignored": {
                    "type": "boolean",
                    "default": false,
                    "description": "Include `.gitignore`-matched paths (security/credential exclusions always remain enforced)."
                },
                "include_patch": {
                    "type": "boolean",
                    "default": false,
                    "description": "Include unified patches in `diff` output."
                },
                "dry_run": {
                    "type": "boolean",
                    "default": false,
                    "description": "Preview planned delivery and conflicts without writing to `source_root`."
                },
                "discard": {
                    "type": "boolean",
                    "default": false,
                    "description": "Allow `cleanup` to discard uncommitted dirty changes in a workspace."
                },
                "delete_project": {
                    "type": "boolean",
                    "default": false,
                    "description": "Also delete the LayerFS project in `cleanup` once no active workspaces remain."
                }
            }
        }),
        move |ctx, args| {
            let manager = manager.clone();
            async move {
                let req: WorkspaceRequest = serde_json::from_value(args)?;
                let value = match req.action.as_str() {
                    "status" => {
                        manager
                            .status(req.workspace.as_deref(), req.project.as_deref())
                            .await
                    }
                    "create" => {
                        let source = req.source.as_deref().ok_or_else(|| {
                            ToolError::from("`create` 需要提供绝对路径 `source`。")
                        })?;
                        if !source.is_absolute() {
                            return Err("`source` 必须是绝对路径。".into());
                        }
                        manager
                            .create_workspace(
                                source,
                                req.name.as_deref(),
                                req.from_baseline,
                                req.fresh_project,
                                req.include_ignored,
                            )
                            .await
                    }
                    "baseline_commit" => {
                        let ws = require_workspace(req.workspace.as_deref(), "baseline_commit")?;
                        manager.commit_baseline(ws, req.message.as_deref()).await
                    }
                    "fork" => {
                        manager
                            .fork_workspace(
                                req.project.as_deref(),
                                req.workspace.as_deref(),
                                req.name.as_deref(),
                                req.at.as_deref(),
                            )
                            .await
                    }
                    "snapshot" => {
                        let ws = require_workspace(req.workspace.as_deref(), "snapshot")?;
                        manager
                            .snapshot_workspace(ws, req.message.as_deref(), false)
                            .await
                    }
                    "restore" => {
                        let ws = require_workspace(req.workspace.as_deref(), "restore")?;
                        let target = req.snapshot.as_deref().or(req.at.as_deref());
                        manager.restore_workspace(ws, target).await
                    }
                    "diff" => {
                        let ws = require_workspace(req.workspace.as_deref(), "diff")?;
                        manager
                            .diff_workspace(ws, req.include_patch, req.include_ignored)
                            .await
                    }
                    "deliver" => {
                        let ws = require_workspace(req.workspace.as_deref(), "deliver")?;
                        manager
                            .deliver_workspace(
                                &ctx.run,
                                ws,
                                req.dry_run,
                                req.paths.as_deref(),
                                req.include_ignored,
                                req.message.as_deref(),
                            )
                            .await
                    }
                    "recover" => manager.recover(req.workspace.as_deref()).await,
                    "cleanup" => {
                        manager
                            .cleanup(
                                req.workspace.as_deref(),
                                req.project.as_deref(),
                                req.keep_workspace.as_deref(),
                                req.discard,
                                req.delete_project,
                            )
                            .await
                    }
                    other => {
                        return Err(format!("不支持的 layerfs_workspace action: `{other}`").into());
                    }
                }
                .map_err(|err| ToolError::from(err.to_string()))?;
                Ok(value.to_string())
            }
        },
    )
}

fn require_workspace<'a>(ws: Option<&'a str>, action: &str) -> Result<&'a str, ToolError> {
    ws.map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ToolError::from(format!("`{action}` 需要提供 `workspace`。")))
}
