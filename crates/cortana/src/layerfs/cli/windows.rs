//! Windows NFS support for the experimental LayerFS host CLI. A live
//! Each agent uses a stable NTFS checkout. Cortana is the only Windows
//! NFS client and closes each short-lived export before publishing changes.
use super::*;
use crate::layerfs::stage::hash_file;
use std::{collections::BTreeMap, fs, io::Write, os::windows::fs::MetadataExt, time::Instant};

type Result<T> = std::result::Result<T, LayerfsError>;
type Manifest = BTreeMap<String, String>;

fn invalid(msg: &str) -> LayerfsError {
    LayerfsError::Invalid(msg.into())
}

pub(super) fn prepare_root(root: &Path) -> Result<()> {
    if !root.try_exists()? {
        let parent = root
            .parent()
            .ok_or_else(|| invalid("需要独立的本机 NTFS 目录"))?;
        cortana_platform::private_dir(parent)?;
        cortana_platform::create_user_only_dir(root)?;
    }
    // The CLI also verifies ownership, DACL, volume and directory identity.
    if fs::symlink_metadata(root)?.file_attributes() & 0x400 != 0 {
        return Err(invalid("LayerFS 存储目录不支持重解析点"));
    }
    Ok(())
}

pub(super) fn probe_host(exe: &Path) -> std::result::Result<(), String> {
    if !exe.with_file_name("layerfs-service.exe").is_file() {
        return Err(
            "缺少配套的 layerfs-service.exe，请将原生 Windows 版本的两个程序放在同一目录。".into(),
        );
    }
    let sc = PathBuf::from(std::env::var_os("SystemRoot").ok_or("缺少 Windows 系统目录")?)
        .join("System32/sc.exe");
    let state = probe_output(&sc, &sc, &["query", "NfsClnt"]).unwrap_or_default();
    if !state.split_whitespace().any(|s| s == "RUNNING") {
        return Err("请在 Windows 功能中启用 Client for NFS 并启动 NfsClnt。".into());
    }
    let help = probe_output(exe, exe, &["workspace", "mount", "--help"])?;
    if !help.contains("--writable") || !help.contains("--host") || !help.contains("UNC") {
        return Err("此 layerfs.exe 不支持原生 Windows NFS 工作区。".into());
    }
    Ok(())
}

fn hex_id(id: &str, len: usize) -> bool {
    id.len() == len && id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn verify_path(path: &Path) -> Result<()> {
    let bad = || invalid("LayerFS 未返回有效的本机可写 UNC 挂载路径");
    let unc = path
        .to_str()
        .and_then(|p| p.strip_prefix(r"\\"))
        .ok_or_else(bad)?;
    let mut parts = unc.split('\\');
    let addr = parts
        .next()
        .and_then(|s| s.parse::<std::net::Ipv4Addr>().ok())
        .ok_or_else(bad)?;
    if !addr.is_loopback()
        || parts.next() != Some("layerfs")
        || !parts.next().is_some_and(|p| hex_id(p, 32))
        || parts.next().is_some()
    {
        return Err(bad());
    }
    Ok(())
}

// Client for NFS uses a legacy code page for file names. Only the private
// transport tree uses escaped components. The source, Git index, checkout,
// manifests and delivery paths keep their original Unicode spelling.
const ESCAPE: &str = "~lf~";

fn encode(name: &str) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    if name.is_ascii() && !name.to_ascii_lowercase().starts_with(ESCAPE) {
        name.to_owned()
    } else {
        format!("{ESCAPE}{}", URL_SAFE_NO_PAD.encode(name))
    }
}

fn decode(name: &str) -> Result<String> {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let value = match name.strip_prefix(ESCAPE) {
        Some(raw) => String::from_utf8(
            URL_SAFE_NO_PAD
                .decode(raw)
                .map_err(|_| invalid("无效的 NFS 文件名"))?,
        )
        .map_err(|_| invalid("无效的 NFS 文件名"))?,
        None => name.to_owned(),
    };
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains(['/', '\\', ':', '\0'])
        || value.ends_with(['.', ' '])
        || encode(&value) != name
    {
        return Err(invalid("Windows NFS 路径无法安全还原"));
    }
    Ok(value)
}

/// Rename only names in the private, already-filtered staging copy.
pub(super) fn encode_staging(dir: &Path) -> Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    // Move names in our reserved namespace first.
    entries.sort_by_key(|e| std::cmp::Reverse(e.file_name().len()));
    for entry in entries {
        let p = entry.path();
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid("无效文件名"))?;
        if fs::symlink_metadata(&p)?.file_attributes() & 0x400 != 0 {
            return Err(invalid("暂存目录不能包含重解析点"));
        }
        if entry.file_type()?.is_dir() {
            encode_staging(&p)?
        }
        let encoded = encode(&name);
        if encoded != name {
            let dest = dir.join(encoded);
            if dest.try_exists()? {
                return Err(invalid("NFS 名称冲突"));
            }
            fs::rename(p, dest)?;
        }
    }
    Ok(())
}

fn is_unc(p: &Path) -> bool {
    matches!(p.components().next(),Some(std::path::Component::Prefix(prefix)) if matches!(prefix.kind(),std::path::Prefix::UNC(..)|std::path::Prefix::VerbatimUNC(..)))
}

fn file_path(root: &Path, rel: &str) -> Result<PathBuf> {
    let mut p = root.to_path_buf();
    for c in rel.split('/') {
        if c.is_empty() || matches!(c, "." | "..") || c.contains([':', '\\', '\0']) {
            return Err(invalid("无效的 Windows 相对路径"));
        }
        if is_unc(root) {
            p.push(encode(c));
        } else {
            p.push(c);
        }
    }
    Ok(p)
}

fn capture(root: &Path) -> Result<Manifest> {
    let md = fs::symlink_metadata(root)?;
    if !md.is_dir() || md.file_attributes() & 0x400 != 0 {
        return Err(invalid("工作区目录已被替换"));
    }
    let mut files = Manifest::new();
    let local = !is_unc(root);
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let p = entry?.path();
            let meta = fs::symlink_metadata(&p)?;
            if meta.file_attributes() & 0x400 != 0 || (!meta.is_dir() && !meta.is_file()) {
                return Err(invalid(
                    "Windows 工作区包含无法可靠提交的重解析点或特殊文件",
                ));
            }
            if meta.is_dir() {
                pending.push(p);
            } else {
                let rel = p
                    .strip_prefix(root)
                    .ok()
                    .and_then(Path::to_str)
                    .ok_or_else(|| invalid("无效的工作区文件名"))?
                    .replace('\\', "/");
                if local && !cortana_platform::is_single_link(&fs::File::open(&p)?)? {
                    return Err(invalid("工作区包含硬链接，无法确认隔离性"));
                }
                let rel = if local {
                    rel
                } else {
                    rel.split('/')
                        .map(decode)
                        .collect::<Result<Vec<_>>>()?
                        .join("/")
                };
                if files.insert(rel, hash_file(&p)?).is_some() {
                    return Err(invalid("NFS 文件名重复"));
                }
            }
        }
    }
    Ok(files)
}

fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec(value).map_err(|e| LayerfsError::Parse(e.to_string()))?;
    let tmp = path.with_extension(format!(
        "{}-{}.tmp",
        std::process::id(),
        crate::layerfs::store::now_ms()
    ));
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(tmp, path)?;
    Ok(())
}

fn load<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    serde_json::from_slice(&fs::read(path)?)
        .map_err(|_| invalid("Windows LayerFS 本地索引无效，已中止操作"))
}

#[derive(Serialize, Deserialize)]
struct Binding {
    path: PathBuf,
    identity: (u32, u64),
    branch: String,
    project: String,
    head: String,
}

fn diff(before: &Manifest, after: &Manifest) -> Vec<DiffItem> {
    before
        .keys()
        .chain(after.keys().filter(|k| !before.contains_key(*k)))
        .filter_map(|key| {
            let change = match (before.get(key), after.get(key)) {
                (None, Some(_)) => "added",
                (Some(_), None) => "deleted",
                (Some(a), Some(b)) if a != b => "modified",
                _ => return None,
            };
            Some(DiffItem {
                path: key.clone(),
                change: change.into(),
                entry_type: "file".into(),
                content: true,
                metadata: false,
                patch: None,
            })
        })
        .collect()
}

impl LayerfsCli {
    fn index_path(&self, commit: &str) -> Result<PathBuf> {
        if !hex_id(commit, 66) {
            return Err(invalid("无效的 Windows LayerFS 提交 ID"));
        }
        Ok(self.root.join(format!("cortana-commit-{commit}.json")))
    }

    fn binding_path(&self, ws: &str) -> Result<PathBuf> {
        let id = ws
            .strip_prefix("host:")
            .filter(|id| hex_id(id, 64))
            .ok_or_else(|| invalid("无效的 Windows LayerFS 工作区 ID"))?;
        Ok(self.root.join(format!("cortana-workspace-{id}.json")))
    }

    pub(crate) async fn probe(&self, enabled: bool) -> LayerfsAvailability {
        let config = LayerfsConfig {
            enabled,
            command: self.command.clone(),
            root: self.root.clone(),
            mount_root: self.mount_root.clone(),
        };
        tokio::task::spawn_blocking(move || LayerfsAvailability::probe(&config))
            .await
            .unwrap_or_else(|_| LayerfsAvailability {
                enabled,
                available: false,
                platform_supported: true,
                version: None,
                reason: Some("LayerFS 检测失败".into()),
            })
    }

    fn binding(&self, ws: &str) -> Result<Binding> {
        let b: Binding = load(&self.binding_path(ws)?)?;
        self.check_path(&b.path)?;
        if cortana_platform::directory_identity(&b.path)? != b.identity {
            return Err(invalid("工作目录已被替换，已拒绝访问"));
        }
        self.index_path(&b.head)?;
        Ok(b)
    }

    fn check_path(&self, p: &Path) -> Result<()> {
        if p.parent() != Some(self.mount_root.as_path())
            || !p
                .file_name()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_prefix("ws-"))
                .is_some_and(|n| n.parse::<u64>().is_ok())
        {
            return Err(invalid("Windows 工作目录与配置不匹配"));
        }
        if fs::symlink_metadata(&self.mount_root)?.file_attributes() & 0x400 != 0 {
            return Err(invalid("工作目录不能是重解析点"));
        }
        Ok(())
    }

    pub(crate) fn matches_endpoint(&self, ws: &str, path: &Path, branch: &str) -> Result<bool> {
        let b = self.binding(ws)?;
        Ok(b.path == path && b.branch == branch)
    }

    async fn open_export(&self, project: &str, branch: &str) -> Result<MountOutput> {
        let v = self
            .run_json(
                &[
                    "workspace",
                    "mount",
                    project,
                    branch,
                    "--host",
                    "--writable",
                ],
                BULK_TIMEOUT,
            )
            .await?;
        let workspace = require_str(&v, "workspace", "mount")?.to_owned();
        let commit = require_str(&v, "commit", "mount")?.to_owned();
        let path = PathBuf::from(require_str(&v, "path", "mount")?);
        verify_path(&path)?;
        self.binding_path(&workspace)?;
        self.index_path(&commit)?;
        if v["outcome"] != "offered" || v["read_only"] != false || v["branch"] != branch {
            return Err(invalid("未确认可写的 Windows LayerFS 工作区"));
        }
        Ok(MountOutput {
            workspace,
            path,
            commit,
        })
    }

    async fn umnt_count(&self, ws: &str) -> Result<u64> {
        let v = self
            .run_json(
                &["workspace", "status", ws, "--observe-unc"],
                DEFAULT_TIMEOUT,
            )
            .await?;
        if v["workspace"] != ws
            || v["activity"] != "Attaching"
            || v["overlay"]["pending_merge"] != false
        {
            return Err(invalid("Windows LayerFS 挂载身份或活动状态未确认"));
        }
        require_str(&v, "umnt_replies", "status")?
            .parse()
            .map_err(|_| invalid("无法确认 NFS 客户端关闭状态"))
    }

    // Agents never touch this UNC. Only this operation owns file handles.
    // Sample before the final access, then wait for a later UMNT acknowledgement.
    async fn drain(&self, export: &MountOutput) -> Result<()> {
        let ws = &export.workspace;
        let n = self.umnt_count(ws).await?;
        fs::read_dir(&export.path)?.next().transpose()?;
        let until = Instant::now() + Duration::from_secs(45);
        while self.umnt_count(ws).await? <= n {
            if Instant::now() > until {
                return Err(invalid("仍有 NFS 客户端访问，已保留工作区"));
            }
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
        let closed = self
            .run_json(
                &["workspace", "unmount", ws, "--confirm-unc-closed"],
                DEFAULT_TIMEOUT,
            )
            .await?;
        if closed["outcome"] != "export_closed" || closed["unmounted"] != false {
            return Err(invalid("NFS 关闭尚未确认"));
        }
        Ok(())
    }

    async fn retire(&self, ws: &str) -> Result<()> {
        let result = self
            .run_json(&["workspace", "unmount", ws], DEFAULT_TIMEOUT)
            .await?;
        if result["cleanup"] != "CLEANED" || result["unmounted"] != true {
            return Err(invalid("工作区清理未确认，请保留运行目录"));
        }
        Ok(())
    }

    pub(crate) async fn workspace_mount(
        &self,
        project: &str,
        branch: &str,
        path: &Path,
        _name: &str,
    ) -> Result<MountOutput> {
        cortana_platform::private_dir(&self.mount_root)?;
        self.check_path(path)?;
        if path.try_exists()? {
            return Err(invalid("本地工作目录已存在，不会覆盖"));
        }
        let export = self.open_export(project, branch).await?;
        let ws = &export.workspace;
        let remote = export.path.clone();
        let dst = path.to_path_buf();
        let copied = tokio::task::spawn_blocking(move || {
            let files = capture(&remote)?;
            cortana_platform::create_private_dir(&dst)?;
            transfer(&remote, &dst, &Manifest::new(), &files)?;
            Ok::<_, LayerfsError>(files)
        })
        .await
        .map_err(|_| invalid("读取工作区基线失败"))?;
        self.drain(&export).await?;
        self.retire(ws).await?;
        let files = copied?;
        let index = self.index_path(&export.commit)?;
        if index.try_exists()? {
            if load::<Manifest>(&index)? != files {
                return Err(invalid("工作区基线与已确认版本不符"));
            }
        } else {
            save(&index, &files)?;
        }
        save(
            &self.binding_path(ws)?,
            &Binding {
                path: path.to_owned(),
                identity: cortana_platform::directory_identity(path)?,
                project: project.to_owned(),
                branch: branch.to_owned(),
                head: export.commit.clone(),
            },
        )?;
        Ok(MountOutput {
            workspace: export.workspace,
            commit: export.commit,
            path: path.to_owned(),
        })
    }

    pub(crate) async fn workspace_status(&self, ws: &str) -> Result<WorkspaceStatusOutput> {
        let b = self.binding(ws)?;
        let index = self.index_path(&b.head)?;
        let count = tokio::task::spawn_blocking(move || {
            let files = capture(&b.path)?;
            Ok::<_, LayerfsError>(diff(&load(&index)?, &files).len() as u64)
        })
        .await
        .map_err(|_| invalid("无法检查工作区"))??;
        Ok(WorkspaceStatusOutput {
            branch: Some(b.branch),
            commit: Some(b.head.clone()),
            branch_head: Some(b.head),
            branch_moved: false,
            has_changes: count != 0,
            changes_count: count,
            state: Some("active".into()),
        })
    }

    pub(crate) async fn workspace_doctor(&self, ws: &str) -> Result<DoctorOutput> {
        let b = self.binding(ws)?;
        let v = self
            .run_json(&["commit", "get", &b.project, &b.head], DEFAULT_TIMEOUT)
            .await?;
        let ok = v["commit"] == b.head && fs::read_dir(&b.path).is_ok();
        Ok(DoctorOutput {
            ok,
            status: Some(if ok { "ok" } else { "unreachable" }.into()),
            message: None,
        })
    }

    pub(crate) async fn workspace_commit(&self, ws: &str, message: &str) -> Result<CommitOutput> {
        let mut b = self.binding(ws)?;
        let before: Manifest = load(&self.index_path(&b.head)?)?;
        let path = b.path.clone();
        let files = tokio::task::spawn_blocking(move || capture(&path))
            .await
            .map_err(|_| invalid("读取工作区失败"))??;
        if files == before {
            return Ok(CommitOutput {
                commit: b.head,
                unchanged: true,
            });
        }
        let export = self.open_export(&b.project, &b.branch).await?;
        let copied = if export.commit != b.head {
            Err(invalid("分支已发生变化，工作区已保留。请勿重复提交"))
        } else {
            let remote = export.path.clone();
            let local = b.path.clone();
            tokio::task::spawn_blocking(move || {
                if capture(&remote)? != before {
                    return Err(invalid("挂载内容与基线不一致"));
                }
                transfer(&local, &remote, &before, &files)?;
                Ok(files)
            })
            .await
            .map_err(|_| invalid("同步工作区失败"))?
        };
        self.drain(&export).await?;
        let files = match copied {
            Ok(files) => files,
            Err(err) => {
                // The complete edits still exist in the private local tree.
                self.retire(&export.workspace).await?;
                return Err(err);
            }
        };
        let v = self
            .run_json(
                &["workspace", "commit", &export.workspace, "-m", message],
                BULK_TIMEOUT,
            )
            .await?;
        let head = require_str(&v, "commit", "commit")?.to_owned();
        if !v["warning"].is_null() || head == b.head {
            return Err(invalid("未能确认 Windows LayerFS 提交"));
        }
        let verified = self
            .run_json(&["commit", "get", &b.project, &head], DEFAULT_TIMEOUT)
            .await?;
        // On the first publication of a fork, LayerFS reports its predecessor
        // as base. Subsequent publications have an explicit parent.
        let prior = verified["parent"]
            .as_str()
            .or_else(|| verified["base"].as_str());
        if verified["commit"] != head
            || verified["branch"] != b.branch
            || prior != Some(b.head.as_str())
        {
            return Err(invalid("未能核对提交的父版本，请保留工作区"));
        }
        save(&self.index_path(&head)?, &files)?;
        b.head = head.clone();
        save(&self.binding_path(ws)?, &b)?;
        self.retire(&export.workspace).await?;
        Ok(CommitOutput {
            commit: head,
            unchanged: false,
        })
    }

    pub(crate) async fn commit_diff(
        &self,
        _project: &str,
        to: &str,
        from: &str,
        _patch: bool,
    ) -> Result<Vec<DiffItem>> {
        Ok(diff(
            &load(&self.index_path(from)?)?,
            &load(&self.index_path(to)?)?,
        ))
    }

    pub(crate) fn export_verified(
        &self,
        mount: Option<&Path>,
        dest: &Path,
        commit: &str,
        rel: &str,
    ) -> Result<()> {
        let root = mount.ok_or_else(|| invalid("缺少 Windows 工作目录"))?;
        self.check_path(root)?;
        let files: Manifest = load(&self.index_path(commit)?)?;
        let digest = files
            .get(rel)
            .ok_or_else(|| invalid("文件不在已提交的清单中"))?;
        let source = root.join(rel);
        if fs::symlink_metadata(&source)?.file_attributes() & 0x400 != 0 {
            return Err(invalid("拒绝从重解析点导出"));
        }
        fs::copy(&source, dest)?;
        if &hash_file(dest)? != digest {
            return Err(invalid("文件在提交后发生变化，已中止交付"));
        }
        Ok(())
    }

    pub(crate) async fn workspace_unmount(
        &self,
        ws: &str,
        discard: bool,
        _force: bool,
    ) -> Result<()> {
        let b = self.binding(ws)?;
        let files = capture(&b.path)?;
        if !discard && load::<Manifest>(&self.index_path(&b.head)?)? != files {
            return Err(invalid("仍有未提交的改动，已保留工作区"));
        }
        fs::remove_dir_all(&b.path)?;
        Ok(())
    }
}

// This is an agent checkout, not the user's source. All NFS writes are
// explicit, flushed and verified before the sole client is disconnected.
fn transfer(src: &Path, dst: &Path, before: &Manifest, after: &Manifest) -> Result<()> {
    for key in before.keys().filter(|key| !after.contains_key(*key)) {
        fs::remove_file(file_path(dst, key)?)?;
    }
    for (key, hash) in after {
        if before.get(key) == Some(hash) {
            continue;
        }
        let target = file_path(dst, key)?;
        fs::create_dir_all(target.parent().ok_or_else(|| invalid("非法路径"))?)?;
        let mut input = fs::File::open(file_path(src, key)?)?;
        let mut output = fs::File::create(target)?;
        std::io::copy(&mut input, &mut output)?;
        output.sync_all()?;
    }
    if capture(dst)? != *after {
        return Err(invalid("工作区同步校验失败"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Temp;

    #[test]
    fn native_names_roundtrip_and_reject_traversal() {
        for name in ["abc", "中文.txt", "~lf~keep", "~LF~case", "a b.rs"] {
            let wire = encode(name);
            assert!(wire.is_ascii());
            assert_eq!(decode(&wire).unwrap(), name);
        }
        for raw in ["..", ".", r"a\b", "c:", "~lf~Li4", "~lf~YS9i"] {
            assert!(decode(raw).is_err());
        }
    }

    #[test]
    fn only_accepts_an_exact_private_loopback_export() {
        let token = "1".repeat(32);
        let unc = format!(r"\\127.0.12.67\layerfs\{token}");
        assert!(verify_path(Path::new(&unc)).is_ok());
        for path in [
            unc.replace("127.0.12.67", "server"),
            unc.replace("127.0.12.67", "192.0.2.5"),
            unc.replace("layerfs", "other"),
            format!(r"{unc}\.."),
            format!(r"{unc}\x"),
            unc[..unc.len() - 1].to_owned(),
        ] {
            assert!(verify_path(Path::new(&path)).is_err());
        }
    }

    #[test]
    fn diff_covers_add_modify_delete_and_skips_identical_bytes() {
        let old = Manifest::from([
            ("a".into(), "1".into()),
            ("b".into(), "2".into()),
            ("same".into(), "3".into()),
        ]);
        let new = Manifest::from([
            ("a".into(), "4".into()),
            ("c".into(), "5".into()),
            ("same".into(), "3".into()),
        ]);
        assert_eq!(
            diff(&old, &new)
                .into_iter()
                .map(|i| (i.path, i.change))
                .collect::<Vec<_>>(),
            [
                ("a".into(), "modified".into()),
                ("b".into(), "deleted".into()),
                ("c".into(), "added".into())
            ]
        );
    }

    #[tokio::test]
    async fn replacement_checkout_and_edited_export_fail_closed() {
        let dir = Temp::new();
        let checkout = dir.0.join("ws-3");
        let cli = LayerfsCli::new(&LayerfsConfig {
            command: "unused.exe".into(),
            root: dir.0.join("private"),
            mount_root: dir.0.clone(),
            enabled: true,
        });
        prepare_root(&cli.root).unwrap();
        let id = format!("host:{}", "1".repeat(64));
        let commit = "a".repeat(66);
        fs::create_dir(&checkout).unwrap();
        fs::write(checkout.join("main.txt"), "first").unwrap();
        save(
            &cli.index_path(&commit).unwrap(),
            &capture(&checkout).unwrap(),
        )
        .unwrap();
        save(
            &cli.binding_path(&id).unwrap(),
            &Binding {
                identity: cortana_platform::directory_identity(&checkout).unwrap(),
                path: checkout.clone(),
                project: "test/project".into(),
                branch: "work".into(),
                head: commit.clone(),
            },
        )
        .unwrap();
        fs::write(checkout.join("main.txt"), "edited").unwrap();
        assert!(
            cli.export_verified(Some(&checkout), &dir.0.join("export"), &commit, "main.txt")
                .is_err()
        );
        assert!(cli.workspace_unmount(&id, false, false).await.is_err());
        fs::rename(&checkout, dir.0.join("moved")).unwrap();
        fs::create_dir(&checkout).unwrap();
        fs::write(checkout.join("unrelated"), "keep").unwrap();
        assert!(cli.workspace_unmount(&id, true, false).await.is_err());
        assert!(checkout.join("unrelated").exists());
        assert!(cli.binding_path("host:../../other").is_err());
        assert!(cli.index_path("../other").is_err());
    }
}
