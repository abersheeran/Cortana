# LayerFS Optional Workspace Backend — Design

## 1. Problem & Goal

Running multiple parallel Code Agent explorations (Claude Code / Codex) on large repositories duplicates dependencies and build caches on disk (for example, 7 Rust `target/` trees previously occupied 46.1 GB locally).

This design integrates [LayerFS](https://github.com/Ephemeral-AI-Lab/layerfs) (`v2.0.1` CLI verified on macOS arm64 host NFS) as an **optional, default-off workspace backend** managed centrally by Cortana:

- **Cortana** owns the full workspace lifecycle: filtered project import, prepared baseline creation (dependencies/build caches), CoW parallel forking, stage snapshots and rollback (including untracked files), conflict-checked safe delivery back to the source directory, crash/mount recovery, and reclamation/cleanup.
- **Claude Code & Codex** stay unmodified in how they work — Cortana simply assigns each session a mounted LayerFS workspace directory as its `cwd`.
- **Future outlook (out of scope here)**: cross-machine remote stores / multi-host mounts; the local store abstraction leaves room for it without adding speculative complexity now.

## 2. Configuration & UX (`设置 → Code Agent → LayerFS`)

```toml
[code_agent.layerfs]
enabled = false       # default false; disabling restores original workflow completely
command = "layerfs"   # optional; supports ~/ and ${VAR} expansion
root = ""             # optional; internal LayerFS home/store (default: <data_dir>/layerfs/store)
mount_root = ""       # optional; host mount parent outside data_dir
```

- **Default OFF**: Omitting `[code_agent.layerfs]` or setting `enabled = false` exposes zero LayerFS tools, spawns zero LayerFS processes, and leaves direct source-directory Code Agent sessions completely unchanged — while still guarding against resuming old LayerFS-managed sessions or launching directly inside `mount_root` / `root` so turned-off restarts cannot miswrite into unmounted/empty mount directories.
- **Restart semantics**: Consistent with `bypass` and `[code_agent]`, Desktop saves edits atomically via `desktop-config` and applies them on backend restart. The Desktop Settings page (`设置 → Code Agent → LayerFS`) displays both live running status vs. saved-pending-restart state and runtime availability (detected version, missing binary, or unsupported platform).
- **Desktop Protocol v4**: `features.code_agent.layerfs` reports `{ enabled, available, platform_supported, version, reason }` without exposing raw command paths or environment secrets.
- **Path isolation**:
  - The workspace ledger (`<data_dir>/layerfs-workspaces.json`) and default internal LayerFS store (`<data_dir>/layerfs/store`) stay inside `data_dir` and are protected by `LocalPaths` (`PathClass::OwnData`) and `FileToolGuard`.
  - Mounted workspaces live **outside** `data_dir` (default: `~/Library/Caches/Cortana/layerfs-mounts` when `data_dir` is `~/.cortana` on macOS, `~/.cache/cortana/layerfs-mounts` on Linux, or `<data_dir_parent>/<data_dir_name>-layerfs-mounts` for custom/isolated data directories) so Code Agent file/shell approvals classify workspace files normally (`PathClass::Normal`) while keeping Cortana's own data protected.

## 3. Security & Filtered Import (Mitigating LayerFS v2.0.1 `.gitignore` Behavior)

Verified against real `layerfs 2.0.1`: `layerfs project init <store>/<project> <folder>` imports every file in `<folder>` and ignores `.gitignore` (and refuses sockets/FIFOs/devices).

Before calling `layerfs project init`, Cortana stages a filtered copy of `source_root` into a private temporary directory and deletes the staging copy immediately after import:

1. **Import scope guard (blocking broad unrelated directories)**:
   - Before staging any files, `validate_import_source` rejects `/` (filesystem root), broad OS/shared directories (`/Users`, `/home`, `/var`, `/tmp`, `/private/tmp`, `/private/var`, `/System`, `/Library`, `/usr`, `/etc`, etc.), `$HOME`, broad personal top-level folders (`$HOME/{Desktop,Documents,Downloads,Pictures,Movies,Music,Public,Applications}` exact match; `$HOME/Library` subtree), and any directory inside or enclosing `data_dir`, `layerfs.root`, `mount_root`, or `backup_root`. Specific project directories nested under e.g. `$HOME/Documents/GitHub/<repo>` remain allowed.
2. **Unconditional security exclusions (never overridable)**:
   - Any path failing `LocalPaths::classify == PathClass::Normal` or `LocalPaths::forbidden_child_path` (`.env`, `.env.*` except templates like `.env.example`, private keys `*.pem`/`*.key`/`id_rsa`, `credentials.*`, `secrets.*`, Cortana config/data, `.claude/settings.local.json`, `.codex/config.toml`).
   - Invisible/control-character paths (`hidden_path`).
   - Unix sockets, FIFOs, and device nodes.
   - Symlinks whose targets are absolute, escape `source_root`, or point to excluded/sensitive paths.
   - Any path overlapping `data_dir`, `LAYERFS_ROOT`, `mount_root`, or delivery backups.
   - **Zero source `.git` copy (clean synthesized offline `.git`)**: Cortana **never copies any file** from `source_root/.git` (no `.git/objects`, commit history, reflogs/`logs`, `FETCH_HEAD`, `ORIG_HEAD`, `packed-refs`, `refs/remotes`, `config`, `hooks`, or nested `**/.git`). When `source_root/.git` exists (regular repo or worktree `.git` gitfile), Cortana initializes a brand-new single-commit local repository inside `staging_dir` over the already-filtered files with `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null`, `hooksPath = /dev/null`, `logallrefupdates = false`, `gpgsign = false`, and zero remotes. Offline `git status`, `git diff`, `git add`, and local `git commit` work inside every mounted workspace with zero historical credential/object leakage.
3. **Noise & `.gitignore` exclusions (default ON)**:
   - Evaluates root/nested `.gitignore` and `.git/info/exclude`, plus transient OS noise (`.DS_Store`, `Thumbs.db`), so unrelated build caches and ignored local files are not imported by default.
4. **Import digest manifest & stale-baseline detection**:
   - Records SHA-256, file mode, and entry kind for every imported working-tree path in `layerfs-workspaces.json` (`base_manifest`) for exact conflict detection during delivery and live drift checks before reusing a project baseline.

## 4. Workspace Lifecycle (`layerfs_workspace` Tool)

When `[code_agent.layerfs].enabled = true`, Cortana exposes a single cohesive tool `layerfs_workspace` (usable in both chat and background tasks):

| Action | Behavior |
| --- | --- |
| `status` | Reports runtime availability, platform support, active projects/workspaces, mount health, and any pending delivery recovery. |
| `create` | Validates `source` scope, checks whether an existing non-superseded project's `base_manifest` still matches live `source` (if `source` changed after delivery or externally, non-destructively marks the old project `superseded` without harming its existing workspaces and imports a fresh project), otherwise reuses the project and its prepared `baseline`, then mounts an isolated host workspace. |
| `baseline_commit` | Commits prepared dependencies/build caches inside an idle workspace onto the project's shared `baseline` branch so future parallel forks inherit them via CoW. Refuses if the workspace is busy. |
| `fork` | Forks a new parallel workspace from a project's `baseline`, an existing workspace, or a specific snapshot/commit (`at`). |
| `snapshot` | Commits the workspace's current state (including untracked files) via `layerfs workspace commit` and records a named snapshot. |
| `restore` | Rolls back an idle workspace to a prior snapshot commit (preserving the same `mount_path` via safety commit + `branch fork --at` + unmount/remount) or discards uncommitted dirty edits, covering untracked files. Refuses if the workspace is busy. |
| `diff` | Compares workspace state against its fork `base_commit`, separating deliverable source changes from ignored build artifacts and reporting any current conflicts against `source_root`. |
| `deliver` | Refuses if the workspace is busy; conflict-checks every deliverable change against `source_root` and `base_manifest`, enforces security exclusions and Cortana's existing file/owner approval policy (respecting `bypass`), backs up overwritten files with pre-/post-write fingerprints, applies changes atomically, marks the project `superseded` on real delivery (and marks the workspace `delivered_commit` only on full delivery), and rolls back safely on failure without clobbering concurrent third-party writes. Supports `dry_run` and selective `paths`. |
| `recover` | Reconciles idle active workspaces after crash/restart/daemon exit (remounting lost host mounts at their exact original `mount_path` from the persistent LayerFS store while skipping busy workspaces in `skipped_busy`) and rolls back any interrupted `PendingDelivery` transaction while preserving concurrent third-party writes. |
| `cleanup` | Unmounts and removes one workspace, all non-selected sibling workspaces (`keep_workspace`), or retires an entire LayerFS project (`delete_project = true`). Always refuses/skips busy workspaces (even with `discard = true`). When `discard = false`, refuses workspaces that have uncommitted dirty edits **or** undelivered committed work (including post-turn auto-checkpoints and partial deliveries). |

## 5. Code Agent Call Chain, Session Discovery, Resume (`续接`), Recovery Boundaries & Zero Silent Fallback

`CodeAgentDispatcher` enforces LayerFS isolation uniformly for both `claude_code` and `codex`:

- **Session discovery by source `cwd`**: `claude_code_sessions` and `codex_sessions` are wrapped transparently so querying with `cwd = <source_root>` (including subdirectories/parents and after backend restarts) discovers both direct sessions and sessions executed inside LayerFS mounts imported from `<source_root>`, enriching LayerFS sessions with `layerfs_managed`, `source_root`, `layerfs_workspace`, `layerfs_project`, `layerfs_state`, and `layerfs_mount_path`.
- **Zero silent fallback (when ON)**: When LayerFS is enabled, any unavailability (missing `layerfs`, unsupported platform or unavailable Windows NFS client, broad/forbidden `cwd`, or mount/init/recovery error) **denies the Code Agent tool call with an explicit error** instead of running directly in the original source directory.
- **Unmounted-mount guard (when OFF)**: When LayerFS is disabled (`enabled = false`), attempting to resume an old LayerFS-managed session or passing a `cwd` inside a recorded workspace mount or `mount_root` / `root` is **explicitly denied**, preventing accidental writes into unmounted/empty mount directories while leaving normal non-LayerFS sessions and source directories unchanged.
- **New session (`session` omitted)**:
  - If `cwd` is already inside an active managed LayerFS workspace, verifies/recovers its mount and proceeds.
  - If `cwd` is a valid project source directory, validates scope, checks baseline freshness against live `source_root` (non-destructively re-importing a new project when `source_root` changed so old workspaces stay intact), mounts a workspace, acquires a RAII busy lease, and rewrites `call.arguments["cwd"]` to the mounted workspace path before invoking `claude_code` / `codex`.
- **Resuming a session (`session` supplied)**:
  - Resolves the bound LayerFS workspace from `(agent, session_id)` in the ledger, falling back to matching the session's recorded `cwd` from `claude-code-sessions.json` / `codex-sessions.json` (handling crashes before `after_tool_call`).
  - Auto-recovers the mount at the exact same `mount_path` if unmounted after restart/crash and acquires a RAII busy lease for the turn (released on normal completion after auto-checkpoint, or immediately via `Drop` if cancelled mid-turn).
  - Refuses explicitly if the bound workspace was destroyed or if the session predates LayerFS (bound to an unmanaged host directory), preventing silent writes to the original directory.
- **Real durability & crash-recovery boundaries (macOS NFS)**:
  - LayerFS v2.0.1 host NFS keeps uncommitted writes in `layerfs-daemon` until `workspace commit`.
  - **What survives crash / restart / daemon exit**: every explicit `snapshot`, `baseline_commit`, `deliver` pre-export commit, and every **post-turn auto-checkpoint** written by Cortana after a Code Agent turn finishes (success or error) is durably committed in the LayerFS store and recoverable at the exact same `mount_path` via `recover` or session resume.
  - **What is NOT guaranteed to survive**: uncommitted writes produced **mid-turn** before the Code Agent turn finishes (and before any explicit `snapshot`) can be lost if `layerfs-daemon` crashes abruptly or the host loses power mid-turn.
  - Commit latency depends on host hardware, filesystem state, and dirty working-set size; Cortana does not assume or guarantee a fixed wall-clock latency.

## 6. Safe Delivery, Conflict Handling & Third-Party-Safe Rollback

Delivery never touches `.git` (root or nested `**/.git`) or any non-`Normal` path class, and by default excludes `.gitignore`-matched build caches (e.g., `target/`, `node_modules/`).

For each deliverable path `P`, Cortana compares `source_root/P` against `project.base_manifest[P]`:
- **Added**: conflicts (`source_created`) if `source_root/P` now exists with different content.
- **Modified**: conflicts (`source_modified` / `source_deleted`) if `source_root/P` changed from its imported digest or disappeared (unless already identical to the workspace version).
- **Deleted**: conflicts (`source_modified_before_delete`) if `source_root/P` was modified after import.

If **any** conflict is detected, delivery aborts before writing a single byte to `source_root` and returns the full conflict list while keeping the workspace snapshot intact. When clean and approved, Cortana persists a `PendingDelivery` journal containing file backups together with each path's pre-delivery (`expected_before`) and planned (`written_entry`) manifest fingerprints, re-verifies live digests right before each atomic temp-file rename, and rolls back on failure or via `recover`. During rollback, each path's live state is re-checked against `expected_before` and `written_entry` (or absence for deletes): paths matching our delivery's effect are restored/removed cleanly, whereas any path concurrently modified, replaced, or created by a third party is **preserved untouched** (reported in `preserved_third_party` with the backup directory retained for manual inspection).

## 7. Platform Compatibility & Verified Upstream LayerFS v2.0.1 Behavior

- **macOS (arm64/x64)**: Supported via LayerFS host loopback NFS mount (`--host`). `--writeback` is unsupported by LayerFS on macOS and is not used.
- **Linux**: Supported via LayerFS host mount (`--host`).
- **Windows** has an experimental native adapter with the requirements and limitations below.
- **Verified upstream LayerFS v2.0.1 CLI behaviors handled by Cortana**:
  - CLI `--json --detail --caller <name>` flags follow the subcommand, and structured error JSON (`Exists`, `NotFound`, `Dirty`, `Conflict`) is written to **stderr** (parsed alongside stdout).
  - `workspace status` emits `changes` as a JSON array with `changes_count: null` when untruncated; `workspace doctor` reports `"status": "ok"` (no boolean `ok` field).
  - `project export --at <commit> --path /<rel>` defaults to `--branch main`; Cortana passes `--branch <workspace.branch>` so forked-branch snapshots export accurately, and skips `commit diff` items with `"type": "dir"` during single-file export.
  - Removed branch names remain reserved until compaction; Cortana assigns monotonic unique branch names (`ws-<seq>`, `baseline-<seq>`).
  - `store compact <store>` reclaims dead object bytes when no `layerfs-daemon` holds the SQLite sidecar, and returns `Conflict: Store sidecar remains after seal` while `layerfs-daemon` remains active after host mounts in v2.0.1. `cleanup` treats `store compact` as best-effort (`freed_bytes: null` when deferred) and never stops the shared `macos-host` machine mid-session.



## 8. Native Windows adapter (experimental)

The [Windows controller draft](https://github.com/Ephemeral-AI-Lab/layerfs/pull/1894) provides a separate host CLI. The [tested revision](https://github.com/NelsonLongxiang/layerfs/blob/055c62be44ef6c168d5f89f6e3e58d40de448434/docs/architecture/api/sdk/windows-nfs.md) also reports version 2.0.1. A version number alone cannot identify this build. Keep the matching `layerfs.exe` and `layerfs-service.exe` together, enable Client for NFS on a trusted single-user host and select the executable in Code Agent settings. Use fresh local NTFS paths. The controller requires a private Store and exclusive use of its loopback NFS endpoints. Cortana does not install a service or change system features.

Windows sandbox accounts cannot reliably use the caller's UNC path as their working directory. Cortana alone opens the native writable export. Each agent gets a stable, private NTFS checkout under `mount_root`. The Store shares the fork baseline, while each local checkout consumes space for one copy of the files. Initialization and checkpoints perform full file hashing. A checkpoint transfers changes, verifies the resulting tree, waits for a later NFS UMNT acknowledgement, closes the export, commits and verifies the resulting history before retiring the overlay. Allow for the Windows NFS idle interval. Changes in the checkout remain local until an explicit delivery passes the existing policy and conflict checks.

- Keep the private Store, Cortana ledger and checkout together. Only Cortana should operate on these branches. A missing or replaced checkout and an unexpected head are errors. Preserve the runtime and inspect uncertain operations before taking any further action.
- File manifests record regular files and hashes. The transport escapes Unicode and reserved names in the private Store. The checkout and user project keep the original names. Reparse points, hard-linked checkout files and unsupported paths are rejected. Empty directories, file modes and inline patch text are outside this adapter's file comparison.
- Use `fork` with `at` for a previous snapshot. In-place restore, automatic reconstruction of a missing checkout, branch/project deletion and compaction are unavailable. Cleanup checks the original directory identity and retains Store history.
- Run the real integration test on an equipped host by setting `CORTANA_REAL_LAYERFS_BIN` to the native executable and running `cargo test -p cortana --bin cortana native_windows_checkpoint_fork_conflict_delivery_and_cleanup -- --ignored`. This exercises the CLI, service, checkpoint, independent fork, restart, conflict handling, delivery and cleanup on disposable files.
