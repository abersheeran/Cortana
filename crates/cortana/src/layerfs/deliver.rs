//! Conflict-checked, crash-safe atomic delivery from a LayerFS commit back to `source_root`.

use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Component, Path, PathBuf},
};

use serde::Serialize;

use crate::policy::{LocalPaths, PathClass, hidden_path, under};

use super::{
    cli::{DiffItem, LayerfsCli, LayerfsError},
    stage::{
        IgnoreMatcher, create_symlink, file_mode, inspect_manifest_entry, is_safe_relative_symlink,
        is_sensitive_path,
    },
    store::{DeliveryBackupItem, EntryKind, ManifestEntry, PendingDelivery, ProjectRecord, now_ms},
};

/// Conflict classification preventing delivery from overwriting someone else's work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConflictKind {
    SourceCreated,
    SourceModified,
    SourceDeleted,
    SourceModifiedBeforeDelete,
    TypeCollision,
    UnsafeTarget,
}

/// One detected delivery conflict against `source_root`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct DeliveryConflict {
    pub(crate) path: String,
    pub(crate) kind: ConflictKind,
    pub(crate) reason: String,
}

/// Planned single-path operation on `source_root`.
#[derive(Clone, Debug)]
pub(crate) enum PlannedOp {
    Write {
        rel_path: String,
        change: String,
        exported_path: PathBuf,
        expected_source: Option<ManifestEntry>,
        workspace_entry: ManifestEntry,
    },
    Delete {
        rel_path: String,
        expected_source: Option<ManifestEntry>,
    },
}

impl PlannedOp {
    pub(crate) fn rel_path(&self) -> &str {
        match self {
            Self::Write { rel_path, .. } | Self::Delete { rel_path, .. } => rel_path,
        }
    }

    pub(crate) fn kind_label(&self) -> &str {
        match self {
            Self::Write { change, .. } => change.as_str(),
            Self::Delete { .. } => "deleted",
        }
    }
}

/// Summary of a planned delivery or diff analysis.
#[derive(Debug)]
pub(crate) struct DeliveryPlan {
    pub(crate) ops: Vec<PlannedOp>,
    pub(crate) skipped_identical: Vec<String>,
    pub(crate) ignored_paths: Vec<String>,
    pub(crate) blocked_security: Vec<String>,
    pub(crate) conflicts: Vec<DeliveryConflict>,
}

/// Build an ignore matcher combining `source_root` and (if present) workspace `.gitignore` rules.
pub(crate) fn build_delivery_matcher(
    source_root: &Path,
    workspace_mount: Option<&Path>,
    paths: &[String],
) -> IgnoreMatcher {
    let mut matcher = IgnoreMatcher::from_root(source_root);
    if let Some(mount) = workspace_mount {
        matcher.load_file("", &mount.join(".gitignore"));
    }
    let mut dirs = BTreeSet::new();
    for rel in paths {
        let mut cur = Path::new(rel);
        while let Some(parent) = cur.parent() {
            if let Some(s) = parent.to_str()
                && !s.is_empty()
            {
                dirs.insert(s.to_owned());
            }
            cur = parent;
        }
    }
    for dir in dirs {
        matcher.load_dir(source_root, &dir);
        if let Some(mount) = workspace_mount {
            matcher.load_dir(mount, &dir);
        }
    }
    matcher
}

/// Filter `commit_diff` entries into deliverable source items, ignored artifacts, and security blocks.
pub(crate) fn classify_diff_items(
    project: &ProjectRecord,
    workspace_mount: Option<&Path>,
    diff_items: &[DiffItem],
    local_paths: &LocalPaths,
    selected_paths: Option<&[String]>,
    include_ignored: bool,
) -> (Vec<DiffItem>, Vec<String>, Vec<String>) {
    let all_paths: Vec<String> = diff_items.iter().map(|i| i.path.clone()).collect();
    let matcher = build_delivery_matcher(&project.source_root, workspace_mount, &all_paths);

    let normalized_selection: Option<Vec<String>> = selected_paths.map(|list| {
        list.iter()
            .map(|p| p.trim().trim_matches('/').to_owned())
            .filter(|p| !p.is_empty())
            .collect()
    });

    let mut deliverable = Vec::new();
    let mut ignored = Vec::new();
    let mut blocked_security = Vec::new();

    for item in diff_items {
        if item.entry_type == "dir" {
            continue;
        }
        let rel = item.path.trim_matches('/');
        if rel.is_empty() || is_git_internal(rel) {
            continue;
        }
        if let Some(ref filter) = normalized_selection
            && !matches_selection(rel, filter)
        {
            continue;
        }
        if !is_safe_rel_path(rel) {
            blocked_security.push(format!("{rel} (非法相对路径)"));
            continue;
        }
        let target = project.source_root.join(rel);
        if hidden_path(&target) || is_sensitive_path(local_paths, &target) {
            blocked_security.push(format!("{rel} (凭据或受保护路径)"));
            continue;
        }
        if !include_ignored && matcher.is_ignored(rel, false) {
            ignored.push(rel.to_owned());
            continue;
        }
        let mut clean = item.clone();
        clean.path = rel.to_owned();
        deliverable.push(clean);
    }

    (deliverable, ignored, blocked_security)
}

/// Export changed files from `delivery_commit` into `export_dir` and conflict-check against `source_root`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_delivery_plan(
    cli: &LayerfsCli,
    project: &ProjectRecord,
    branch: &str,
    workspace_mount: Option<&Path>,
    delivery_commit: &str,
    diff_items: &[DiffItem],
    export_dir: &Path,
    local_paths: &LocalPaths,
    selected_paths: Option<&[String]>,
    include_ignored: bool,
) -> Result<DeliveryPlan, LayerfsError> {
    let (deliverable, ignored_paths, mut blocked_security) = classify_diff_items(
        project,
        workspace_mount,
        diff_items,
        local_paths,
        selected_paths,
        include_ignored,
    );

    fs::create_dir_all(export_dir)?;
    #[cfg(windows)]
    let _ = branch;

    let mut ops = Vec::new();
    let mut skipped_identical = Vec::new();
    let mut conflicts = Vec::new();

    for item in deliverable {
        let rel = &item.path;
        let source_path = project.source_root.join(rel);

        if let Some(reason) = check_parent_symlink_escape(&project.source_root, &source_path) {
            conflicts.push(DeliveryConflict {
                path: rel.clone(),
                kind: ConflictKind::UnsafeTarget,
                reason,
            });
            continue;
        }

        let base_entry = project.base_manifest.get(rel).cloned();
        let current_source = match fs::symlink_metadata(&source_path) {
            Ok(meta) if meta.file_type().is_dir() => {
                conflicts.push(DeliveryConflict {
                    path: rel.clone(),
                    kind: ConflictKind::TypeCollision,
                    reason: "源目录中同名路径已是目录，无法交付为文件".into(),
                });
                continue;
            }
            Ok(_) => inspect_manifest_entry(&source_path)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(LayerfsError::Io(err)),
        };

        if item.change == "deleted" {
            match (&base_entry, &current_source) {
                (_, None) => skipped_identical.push(rel.clone()),
                (Some(base), Some(curr)) if base == curr => {
                    ops.push(PlannedOp::Delete {
                        rel_path: rel.clone(),
                        expected_source: current_source,
                    });
                }
                (Some(_), Some(_)) => {
                    conflicts.push(DeliveryConflict {
                        path: rel.clone(),
                        kind: ConflictKind::SourceModifiedBeforeDelete,
                        reason: "源目录中该文件自导入后已被他人修改，不能直接删除".into(),
                    });
                }
                (None, Some(_)) => {
                    conflicts.push(DeliveryConflict {
                        path: rel.clone(),
                        kind: ConflictKind::SourceCreated,
                        reason: "源目录中存在导入时未记录的同名文件，拒绝删除".into(),
                    });
                }
            }
            continue;
        }

        // Added or modified: export single path from immutable LayerFS commit.
        let export_dest = export_dir.join(rel);
        if let Some(parent) = export_dest.parent() {
            fs::create_dir_all(parent)?;
        }
        #[cfg(windows)]
        cli.export_verified(workspace_mount, &export_dest, delivery_commit, rel)?;
        #[cfg(not(windows))]
        cli.project_export_path(
            &project.layerfs_project,
            branch,
            &export_dest,
            delivery_commit,
            rel,
        )
        .await?;

        let exported_meta = fs::symlink_metadata(&export_dest)?;
        if exported_meta.file_type().is_dir() {
            // Directory-only entry in commit diff; parent directories are created with files.
            continue;
        }
        if exported_meta.file_type().is_symlink() {
            let target = fs::read_link(&export_dest)?;
            if !is_safe_relative_symlink(&project.source_root, &source_path, &target, local_paths) {
                blocked_security.push(format!("{rel} (越界或敏感符号链接)"));
                continue;
            }
        }
        let Some(ws_entry) = inspect_manifest_entry(&export_dest)? else {
            continue;
        };

        if current_source.as_ref() == Some(&ws_entry) {
            skipped_identical.push(rel.clone());
            continue;
        }

        match (&base_entry, &current_source) {
            (None, None) => {
                ops.push(PlannedOp::Write {
                    rel_path: rel.clone(),
                    change: "added".into(),
                    exported_path: export_dest,
                    expected_source: None,
                    workspace_entry: ws_entry,
                });
            }
            (None, Some(_)) => {
                conflicts.push(DeliveryConflict {
                    path: rel.clone(),
                    kind: ConflictKind::SourceCreated,
                    reason: "源目录在导入后新增了同名且内容不同的文件".into(),
                });
            }
            (Some(base), Some(curr)) if base == curr => {
                ops.push(PlannedOp::Write {
                    rel_path: rel.clone(),
                    change: "modified".into(),
                    exported_path: export_dest,
                    expected_source: current_source,
                    workspace_entry: ws_entry,
                });
            }
            (Some(_), None) => {
                conflicts.push(DeliveryConflict {
                    path: rel.clone(),
                    kind: ConflictKind::SourceDeleted,
                    reason: "源目录中该文件自导入后已被删除".into(),
                });
            }
            (Some(_), Some(_)) => {
                conflicts.push(DeliveryConflict {
                    path: rel.clone(),
                    kind: ConflictKind::SourceModified,
                    reason: "源目录中该文件自导入后已被他人修改".into(),
                });
            }
        }
    }

    Ok(DeliveryPlan {
        ops,
        skipped_identical,
        ignored_paths,
        blocked_security,
        conflicts,
    })
}

/// Outcome of rolling back a failed or interrupted delivery transaction.
#[derive(Clone, Debug, Default)]
pub(crate) struct RollbackReport {
    /// Relative paths cleanly restored to their pre-delivery state (or removed if newly created).
    pub(crate) restored: Vec<String>,
    /// Relative paths intentionally left untouched because a third party modified/created them
    /// after delivery started; backups remain on disk for manual inspection.
    pub(crate) preserved_third_party: Vec<String>,
}

/// Build backup copies before mutating `source_root`, returning a crash-recoverable [`PendingDelivery`].
pub(crate) fn create_delivery_backup(
    tx_id: &str,
    workspace_id: &str,
    source_root: &Path,
    delivery_commit: &str,
    backup_dir: &Path,
    ops: &[PlannedOp],
) -> Result<PendingDelivery, LayerfsError> {
    fs::create_dir_all(backup_dir)?;
    let mut items = Vec::with_capacity(ops.len());
    for (idx, op) in ops.iter().enumerate() {
        let rel = op.rel_path();
        let src = source_root.join(rel);
        let (written_entry, was_delete) = match op {
            PlannedOp::Write {
                workspace_entry, ..
            } => (Some(workspace_entry.clone()), false),
            PlannedOp::Delete { .. } => (None, true),
        };
        let expected_before = inspect_manifest_entry(&src)?;
        match fs::symlink_metadata(&src) {
            Ok(meta) if meta.file_type().is_file() => {
                let backup_path = backup_dir.join(format!("item-{idx}.bak"));
                fs::copy(&src, &backup_path)?;
                items.push(DeliveryBackupItem {
                    rel_path: rel.to_owned(),
                    existed_before: true,
                    backup_path: Some(backup_path),
                    symlink_target: None,
                    mode: Some(file_mode(&meta)),
                    expected_before,
                    written_entry,
                    was_delete,
                });
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = fs::read_link(&src)?;
                items.push(DeliveryBackupItem {
                    rel_path: rel.to_owned(),
                    existed_before: true,
                    backup_path: None,
                    symlink_target: Some(target),
                    mode: None,
                    expected_before,
                    written_entry,
                    was_delete,
                });
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                items.push(DeliveryBackupItem {
                    rel_path: rel.to_owned(),
                    existed_before: false,
                    backup_path: None,
                    symlink_target: None,
                    mode: None,
                    expected_before: None,
                    written_entry,
                    was_delete,
                });
            }
            Ok(_) => {
                return Err(LayerfsError::Invalid(format!(
                    "交付备份失败：源路径不是普通文件或符号链接 ({rel})"
                )));
            }
            Err(err) => return Err(LayerfsError::Io(err)),
        }
    }
    Ok(PendingDelivery {
        tx_id: tx_id.to_owned(),
        workspace_id: workspace_id.to_owned(),
        source_root: source_root.to_path_buf(),
        delivery_commit: delivery_commit.to_owned(),
        backup_dir: backup_dir.to_path_buf(),
        items,
        started_at: now_ms(),
    })
}

/// Apply all planned operations atomically, re-verifying source digests right before each write.
///
/// On any failure, automatically rolls back every change using `pending` while refusing to
/// clobber concurrent third-party writes in `source_root`.
pub(crate) fn apply_delivery_ops(
    source_root: &Path,
    ops: &[PlannedOp],
    local_paths: &LocalPaths,
    pending: &PendingDelivery,
) -> Result<(), LayerfsError> {
    let apply_result: Result<(), LayerfsError> = (|| {
        for op in ops {
            let rel = op.rel_path();
            let dest = source_root.join(rel);
            if let Some(reason) = check_parent_symlink_escape(source_root, &dest) {
                return Err(LayerfsError::Invalid(format!(
                    "交付中止（{rel}）：{reason}"
                )));
            }
            if local_paths.classify(&dest, &dest) != PathClass::Normal {
                return Err(LayerfsError::Invalid(format!(
                    "交付中止（{rel}）：路径属于受保护类别"
                )));
            }

            // Re-verify source digest immediately before mutating (close TOCTOU window).
            let live = inspect_manifest_entry(&dest)?;
            let expected = match op {
                PlannedOp::Write {
                    expected_source, ..
                }
                | PlannedOp::Delete {
                    expected_source, ..
                } => expected_source,
            };
            if &live != expected {
                return Err(LayerfsError::Invalid(format!(
                    "交付中止（{rel}）：源目录文件在交付期间发生并发改动，已触发回滚"
                )));
            }

            match op {
                PlannedOp::Write {
                    exported_path,
                    workspace_entry,
                    ..
                } => {
                    if let Some(parent) = dest.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    match workspace_entry.kind {
                        EntryKind::File => {
                            atomic_write_file(exported_path, &dest, workspace_entry.mode)?;
                        }
                        EntryKind::Symlink => {
                            let target = fs::read_link(exported_path)?;
                            let tmp_link = sibling_tmp_path(&dest, "link");
                            let _ = fs::remove_file(&tmp_link);
                            create_symlink(&target, &tmp_link)?;
                            if let Err(err) = fs::rename(&tmp_link, &dest) {
                                let _ = fs::remove_file(&tmp_link);
                                return Err(LayerfsError::Io(err));
                            }
                        }
                    }
                }
                PlannedOp::Delete { .. } => {
                    if fs::symlink_metadata(&dest).is_ok() {
                        fs::remove_file(&dest)?;
                    }
                }
            }
        }
        Ok(())
    })();

    if let Err(err) = apply_result {
        return Err(match rollback_pending_delivery(pending) {
            Ok(report) if !report.preserved_third_party.is_empty() => {
                LayerfsError::Invalid(format!(
                    "{err}；回滚检测到第三方并发写入，已保留未覆盖路径：{}（原备份保留在 {}）",
                    report.preserved_third_party.join(", "),
                    pending.backup_dir.display()
                ))
            }
            Ok(_) => err,
            Err(rb) => LayerfsError::Invalid(format!(
                "{err}；回滚备份时亦出现异常：{rb}（备份保留在 {}）",
                pending.backup_dir.display()
            )),
        });
    }
    Ok(())
}

/// Restore `source_root` to its pre-delivery state from a [`PendingDelivery`] journal,
/// never overwriting or deleting files concurrently written/changed by a third party.
pub(crate) fn rollback_pending_delivery(
    pending: &PendingDelivery,
) -> Result<RollbackReport, LayerfsError> {
    let mut report = RollbackReport::default();
    let mut first_err: Option<LayerfsError> = None;

    for item in pending.items.iter().rev() {
        let dest = pending.source_root.join(&item.rel_path);
        if check_parent_symlink_escape(&pending.source_root, &dest).is_some() {
            report.preserved_third_party.push(item.rel_path.clone());
            continue;
        }

        // Inspect live target safely without treating a concurrently created directory as an error.
        let live_now = match fs::symlink_metadata(&dest) {
            Ok(meta) if !meta.file_type().is_file() && !meta.file_type().is_symlink() => {
                report.preserved_third_party.push(item.rel_path.clone());
                continue;
            }
            Ok(_) => match inspect_manifest_entry(&dest) {
                Ok(entry) => entry,
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    continue;
                }
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(LayerfsError::Io(err));
                }
                continue;
            }
        };

        // Guard against clobbering concurrent third-party writes whenever journal fingerprints exist.
        let has_fingerprints =
            item.expected_before.is_some() || item.written_entry.is_some() || item.was_delete;
        if has_fingerprints {
            if live_now == item.expected_before {
                // Already matches pre-delivery state (write/delete never applied or already restored).
                continue;
            }
            let matches_our_effect = if item.was_delete {
                live_now.is_none()
            } else {
                live_now == item.written_entry
            };
            if !matches_our_effect {
                // Third party concurrently modified, replaced, or created this path — preserve it!
                report.preserved_third_party.push(item.rel_path.clone());
                continue;
            }
        }

        let res: Result<(), LayerfsError> = if item.existed_before {
            if let Some(parent) = dest.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Some(ref backup) = item.backup_path {
                if backup.exists() {
                    atomic_write_file(backup, &dest, item.mode.unwrap_or(0o644))
                } else {
                    Ok(())
                }
            } else if let Some(ref target) = item.symlink_target {
                let tmp = sibling_tmp_path(&dest, "rb");
                let _ = fs::remove_file(&tmp);
                create_symlink(target, &tmp).and_then(|()| {
                    fs::rename(&tmp, &dest).map_err(|err| {
                        let _ = fs::remove_file(&tmp);
                        LayerfsError::Io(err)
                    })
                })
            } else {
                Ok(())
            }
        } else {
            match fs::symlink_metadata(&dest) {
                Ok(_) => fs::remove_file(&dest).map_err(LayerfsError::Io),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(LayerfsError::Io(err)),
            }
        };
        match res {
            Ok(()) => report.restored.push(item.rel_path.clone()),
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }

    // Only delete backup files when every path rolled back cleanly without third-party preservation.
    if first_err.is_none() && report.preserved_third_party.is_empty() {
        let _ = fs::remove_dir_all(&pending.backup_dir);
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(report),
    }
}

fn atomic_write_file(src: &Path, dest: &Path, mode: u32) -> Result<(), LayerfsError> {
    let tmp = sibling_tmp_path(dest, "dlv");
    let data = fs::read(src)?;
    {
        let mut f = OpenOptions::new().create_new(true).write(true).open(&tmp)?;
        f.write_all(&data)?;
        f.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode & 0o7777));
    }
    #[cfg(not(unix))]
    let _ = mode;
    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(LayerfsError::Io(err));
    }
    Ok(())
}

fn sibling_tmp_path(dest: &Path, tag: &str) -> PathBuf {
    let name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp_name = format!(".cortana-{tag}-{}-{}-{name}", std::process::id(), now_ms());
    dest.with_file_name(tmp_name)
}

fn is_git_internal(rel: &str) -> bool {
    rel.split('/')
        .any(|comp| comp == ".git" || (cfg!(windows) && comp.eq_ignore_ascii_case(".git")))
}

fn is_safe_rel_path(rel: &str) -> bool {
    let path = Path::new(rel);
    if path.is_absolute() {
        return false;
    }
    let mut has_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            _ => return false,
        }
    }
    has_normal
}

fn matches_selection(rel: &str, selected: &[String]) -> bool {
    selected.iter().any(|entry| {
        rel == entry
            || rel
                .strip_prefix(entry.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Ensure no existing ancestor directory of `dest` under `source_root` is a symlink escaping `source_root`.
fn check_parent_symlink_escape(source_root: &Path, dest: &Path) -> Option<String> {
    let rel = dest.strip_prefix(source_root).ok()?;
    let mut cur = source_root.to_path_buf();
    let components: Vec<_> = rel.components().collect();
    // Check all parent directories (every component except the final filename).
    for comp in components.iter().take(components.len().saturating_sub(1)) {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Some(format!(
                    "父路径 `{}` 为符号链接，拒绝经由符号链接目录交付",
                    cur.display()
                ));
            }
            Ok(meta) if !meta.file_type().is_dir() => {
                return Some(format!("父路径 `{}` 已存在且不是目录", cur.display()));
            }
            Ok(_) => {
                if let Ok(resolved) = fs::canonicalize(&cur)
                    && !under(&resolved, source_root)
                {
                    return Some(format!("父路径 `{}` 解析后越界源目录", cur.display()));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            Err(_) => break,
        }
    }
    None
}
