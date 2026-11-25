use std::{
    io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use cap_fs_ext::DirExt;
use cap_std::fs::Dir;
use cortana_core::BoxError;
use percent_encoding::percent_decode_str;
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::{self, Instant},
};
use url::Url;

use crate::tree::{normal_component, open_dir, relative_path};

pub(crate) enum Source {
    Local(PathBuf),
    Git(GitSource),
}

pub(crate) struct GitSource {
    pub(crate) url: String,
    pub(crate) git_ref: Option<String>,
    pub(crate) subpath: Option<String>,
}

impl Source {
    pub(crate) fn parse(
        source: &str,
        subpath: Option<&str>,
        home: Option<&Path>,
    ) -> Result<Self, BoxError> {
        if source.contains('\0') {
            return Err("来源不能包含 NUL 字符".into());
        }
        let local = if let Some(relative) = source.strip_prefix("~/") {
            let home = home
                .filter(|path| path.is_absolute())
                .ok_or("找不到主目录，无法展开 ~/")?;
            Some(home.join(relative.trim_start_matches('/')))
        } else {
            let path = Path::new(source);
            path.is_absolute().then(|| path.to_path_buf())
        };
        if let Some(path) = local {
            if subpath.is_some() {
                return Err("本机目录后面不能再指定仓库内路径".into());
            }
            return Ok(Self::Local(path));
        }
        let endpoint = source
            .split_once("://")
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("https"))
            .map(|(_, endpoint)| endpoint)
            .ok_or("来源必须是本机绝对路径、以 ~/ 开头的路径或 https:// Git 地址")?;
        if source.contains('\\') || source.chars().any(char::is_control) {
            return Err("Git 地址含无效字符".into());
        }
        let endpoint = endpoint.split(['?', '#']).next().unwrap_or_default();
        let (authority, raw_path) = endpoint.split_once('/').unwrap_or((endpoint, ""));
        if authority.is_empty() || authority.contains('@') {
            return Err("Git 地址必须有主机名，且不能包含用户名或密码".into());
        }
        let mut url = Url::parse(source).map_err(|_| "Git 地址无效")?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err("Git 地址不能包含用户名或密码".into());
        }
        url.set_query(None);
        url.set_fragment(None);
        url.path_segments_mut()
            .expect("HTTPS URL has a path")
            .pop_if_empty();
        if subpath.is_some_and(|path| !relative_path(path)) {
            return Err("仓库内路径必须由 / 分隔，不能包含空组件、. 或 ..".into());
        }
        let mut git_ref = None;
        let mut inside = subpath.map(str::to_owned);
        if url.host_str() == Some("github.com") {
            let parts = raw_path
                .strip_suffix('/')
                .unwrap_or(raw_path)
                .split('/')
                .map(|part| percent_decode_str(part).decode_utf8())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| "GitHub 地址的路径不是有效的 UTF-8")?;
            if let [owner, repo, kind, rest @ ..] = parts.as_slice()
                && matches!(kind.as_ref(), "tree" | "blob")
            {
                if !parts
                    .iter()
                    .all(|part| normal_component(part) && !part.contains('\\'))
                {
                    return Err("GitHub 地址含无效的路径组件".into());
                }
                let Some((reference, path)) = rest.split_first() else {
                    return Err("GitHub 地址缺少分支、标签或提交".into());
                };
                if reference.starts_with('+') || reference.contains([':', '*']) {
                    return Err("GitHub 地址中的分支、标签或提交无效".into());
                }
                let path = if kind == "blob" {
                    match path.split_last() {
                        Some((file, parent)) if file == "SKILL.md" => parent,
                        _ => return Err("GitHub 文件地址必须指向 SKILL.md".into()),
                    }
                } else {
                    path
                };
                if (kind == "blob" || !path.is_empty()) && inside.is_some() {
                    return Err("GitHub 地址已包含仓库内路径，不能再另写路径".into());
                }
                if !path.is_empty() {
                    inside = Some(path.join("/"));
                }
                git_ref = Some(reference.to_string());
                url.path_segments_mut()
                    .expect("HTTPS URL has a path")
                    .clear()
                    .extend([owner.as_ref(), repo.as_ref()]);
            }
        }
        Ok(Self::Git(GitSource {
            url: url.into(),
            git_ref,
            subpath: inside,
        }))
    }
}

impl GitSource {
    pub(crate) async fn fetch(&self, git: &Path, checkout: &Path) -> Result<String, BoxError> {
        let deadline = Instant::now() + Duration::from_secs(300);
        run_git(git, checkout, deadline, &["init", "--template="]).await?;
        // Checkout attributes can select the owner's configured smudge filters. Override
        // that attribute locally before accepting any repository content.
        let worktree = open_dir(checkout)?;
        worktree.create_dir_all(".git/info")?;
        worktree.write(".git/info/attributes", b"* -filter\n")?;
        let fetched = run_git(
            git,
            checkout,
            deadline,
            &[
                "fetch",
                "--depth",
                "1",
                "--no-tags",
                "--no-recurse-submodules",
                "--",
                &self.url,
                self.git_ref.as_deref().unwrap_or("HEAD"),
            ],
        )
        .await;
        if let Err(error) = fetched {
            if self.git_ref.is_some() {
                return Err(format!("{error}。GitHub 地址不支持含 / 的分支名").into());
            }
            return Err(error);
        }
        run_git(
            git,
            checkout,
            deadline,
            &["checkout", "--detach", "FETCH_HEAD"],
        )
        .await?;
        let commit = run_git(git, checkout, deadline, &["rev-parse", "HEAD"]).await?;
        let commit = commit.trim();
        if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("git rev-parse HEAD 没有返回有效的提交 SHA".into());
        }
        Ok(commit.to_owned())
    }

    pub(crate) fn selected_dir(&self, checkout: &Path) -> Result<Dir, BoxError> {
        let mut dir = open_dir(checkout)?;
        if let Some(path) = &self.subpath {
            for part in path.split('/') {
                dir = dir
                    .open_dir_nofollow(part)
                    .map_err(|error| format!("无法打开仓库内的目录 {path:?}：{error}"))?;
            }
        }
        Ok(dir)
    }
}

async fn run_git(
    git: &Path,
    dir: &Path,
    deadline: Instant,
    args: &[&str],
) -> Result<String, BoxError> {
    let operation = args[0];
    let mut command = Command::new(git);
    command
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "/usr/bin/false")
        .env("GIT_ALLOW_PROTOCOL", "https")
        .args([
            "--git-dir=.git",
            "--work-tree=.",
            "-c",
            "protocol.allow=never",
            "-c",
            "protocol.https.allow=always",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.symlinks=true",
            "-c",
            "submodule.recurse=false",
            "-c",
            "credential.interactive=false",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true);
    // Repository discovery and storage must stay in the fresh checkout, even when
    // Cortana was launched from a Git hook or an alternate worktree.
    for key in [
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
    ] {
        command.env_remove(key);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("无法启动 git {operation}：{error}"))?;
    let _group = ProcessGroup(
        child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw),
    );
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let (status, stdout, stderr) = time::timeout_at(deadline, async {
        tokio::try_join!(child.wait(), drain(stdout), drain(stderr))
    })
    .await
    .map_err(|_| format!("git {operation} 超过安装的 300 秒时限"))?
    .map_err(|error| format!("git {operation} 失败：{error}"))?;
    if !status.success() {
        return Err(format!("git {operation} 失败（{status}）：{}", stderr.trim()).into());
    }
    Ok(stdout)
}

struct ProcessGroup(Option<Pid>);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            let _ = kill_process_group(group, Signal::KILL);
        }
    }
}

async fn drain(mut pipe: impl AsyncRead + Unpin) -> io::Result<String> {
    const LIMIT: usize = 2_000;
    let mut kept = Vec::new();
    let mut clipped = false;
    let mut chunk = [0; 4096];
    loop {
        let count = pipe.read(&mut chunk).await?;
        if count == 0 {
            break;
        }
        let available = count.min(LIMIT - kept.len());
        kept.extend_from_slice(&chunk[..available]);
        clipped |= count > available;
    }
    let mut text = String::from_utf8_lossy(&kept).into_owned();
    if clipped {
        text.push('…');
    }
    Ok(text)
}
