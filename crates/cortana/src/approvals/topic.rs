use std::{
    collections::VecDeque,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use super::{ApprovalOptions, State};
use crate::policy::{LocalPaths, same, shell::CommandLine, under};

const MAX_TAPES: usize = 64;
const MAX_SCOPES: usize = 64;

pub(super) struct TopicAllows {
    pub(super) auth_scope: String,
    sequence: u64,
    scopes: VecDeque<TopicScope>,
}

#[derive(PartialEq, Eq)]
pub(crate) enum TopicScope {
    #[cfg(target_os = "macos")]
    Application(i32, String),
    Shell(ShellTopicScope),
    File(FileTopicScope),
    SendFile(FileTopicScope),
    McpSite(McpSiteTopicScope),
}

impl TopicScope {
    pub(crate) fn at_approval(mut self) -> Option<Self> {
        if let Self::Shell(ShellTopicScope::Script {
            interpreter,
            resolved,
            sha256,
        }) = &mut self
        {
            // Bind the grant to the bytes on disk when the owner makes the choice.
            *sha256 = script_digest(resolved, interpreter.is_none()).ok()??;
        }
        Some(self)
    }
}

/// An in-memory grant for one MCP server and a normalized site.
#[derive(PartialEq, Eq)]
pub(crate) struct McpSiteTopicScope {
    /// MCP server name.
    pub(crate) server: String,
    /// The approved host and optional port.
    pub(crate) site: String,
}

impl McpSiteTopicScope {
    /// The scope shown on an approval card.
    pub(crate) fn description(&self) -> String {
        format!(
            "允许：在当前上下文或该后台任务内访问 {} 及其子域名。为完成你的明确要求，可直接填写并提交必要信息。超出范围、涉及凭据或上传本地文件时仍会询问。",
            self.site
        )
    }
}

#[derive(PartialEq, Eq)]
pub(crate) enum ShellTopicScope {
    Script {
        interpreter: Option<String>,
        resolved: PathBuf,
        sha256: [u8; 32],
    },
    CommandPrefix {
        prefix: Vec<String>,
    },
    ExactCommand {
        cwd: PathBuf,
        command: String,
    },
}

impl ShellTopicScope {
    pub(crate) fn for_command(cwd: &Path, line: &CommandLine<'_>) -> Option<Self> {
        if !cfg!(windows) {
            if let Some((interpreter, resolved)) = line.local_script(cwd)
                && let Ok(Some(sha256)) = script_digest(&resolved, interpreter.is_none())
            {
                return Some(Self::Script {
                    interpreter,
                    resolved,
                    sha256,
                });
            }
            if let Some(prefix) = line.command_prefix() {
                return Some(Self::CommandPrefix { prefix });
            }
        }
        #[cfg(unix)]
        let cwd = cwd.canonicalize().ok()?;
        #[cfg(windows)]
        let cwd = cortana_platform::resolve_local_dir_no_network(cwd).ok()?;
        Some(Self::ExactCommand {
            cwd,
            command: line.original.trim().to_owned(),
        })
    }

    pub(crate) fn description(&self) -> String {
        let scope = match self {
            Self::Script {
                interpreter,
                resolved,
                ..
            } => {
                let interpreter = interpreter
                    .as_ref()
                    .map_or(String::new(), |name| format!("{name} "));
                format!(
                    "{interpreter}{}（脚本内容不变时）",
                    cortana_files::shown_path(resolved)
                )
            }
            Self::CommandPrefix { prefix } => format!("{}（单条命令的词前缀）", prefix.join(" ")),
            Self::ExactCommand { cwd, command } => format!(
                "目录 {} 中的命令 {}",
                cortana_files::shown_path(cwd),
                command.replace(['\r', '\n'], " ↵ ")
            ),
        };
        format!("暂时允许：{scope}")
    }
}

fn script_digest(path: &Path, require_shebang: bool) -> io::Result<Option<[u8; 32]>> {
    let mut file = cortana_platform::read_regular(path)?;
    let before = file.metadata()?;
    if !before.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut digest = Sha256::new();
    if require_shebang {
        // A direct executable could be a general-purpose binary. Its arguments need an exact grant.
        let mut marker = [0; 2];
        match file.read_exact(&mut marker) {
            Ok(()) if &marker == b"#!" => digest.update(marker),
            Ok(()) => return Ok(None),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    let mut buffer = [0; 16_384];
    loop {
        let len = file.read(&mut buffer)?;
        if len == 0 {
            break;
        }
        digest.update(&buffer[..len]);
    }
    let after = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    if !after.is_file()
        || before.len() != after.len()
        || before.modified()? != after.modified()?
        || before.created()? != after.created()?
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(unix)]
    if !after.is_file()
        || before.dev() != after.dev()
        || before.ino() != after.ino()
        || before.mtime() != after.mtime()
        || before.mtime_nsec() != after.mtime_nsec()
        || before.ctime() != after.ctime()
        || before.ctime_nsec() != after.ctime_nsec()
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(Some(digest.finalize().into()))
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn only_direct_scripts_can_grant_subsequent_invocations_with_other_arguments() {
        let dir = crate::test_support::Temp::new();
        let command = "./fixture first";
        let file = dir.0.join("fixture");
        fs::write(&file, b"\x7fELFfixture").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(
            ShellTopicScope::for_command(&dir.0, &CommandLine::parse(command)),
            Some(ShellTopicScope::ExactCommand { .. })
        ));
        let script = b"#!/bin/sh\nprintf safe\n";
        fs::write(&file, script).unwrap();
        let expected: [u8; 32] = Sha256::digest(script).into();
        assert!(
            matches!(ShellTopicScope::for_command(&dir.0, &CommandLine::parse(command)), Some(ShellTopicScope::Script {
            interpreter: None, sha256, ..
        }) if sha256 == expected)
        );
    }
}

#[derive(PartialEq, Eq)]
pub(crate) enum FileTopicScope {
    Subtree(PathBuf),
    File(PathBuf),
}

impl FileTopicScope {
    pub(crate) fn for_path(paths: &LocalPaths, path: &Path) -> Option<Self> {
        let parent = path.parent()?;
        let root = parent.parent().is_none()
            || paths
                .home_roots()
                .any(|home| same(parent, home) || same(parent, &home.join("Library")));
        #[cfg(windows)]
        let root = root || paths.windows_grant_root(parent);
        Some(if root {
            Self::File(path.to_owned())
        } else {
            Self::Subtree(parent.to_owned())
        })
    }

    pub(crate) fn matches(&self, path: &Path) -> bool {
        match self {
            Self::Subtree(root) => under(path, root),
            Self::File(file) => same(path, file),
        }
    }

    pub(crate) fn description(&self) -> String {
        let scope = match self {
            Self::Subtree(root) => format!("目录 {} 及其子树", cortana_files::shown_path(root)),
            Self::File(file) => format!("仅文件 {}", cortana_files::shown_path(file)),
        };
        format!("暂时允许：{scope}")
    }
}

pub(crate) fn options<T>(scope: Option<&T>) -> ApprovalOptions {
    if scope.is_some() {
        ApprovalOptions::Topic
    } else {
        ApprovalOptions::Once
    }
}

impl State {
    pub(super) fn grant(&mut self, tape: &str, auth_scope: &str, scope: TopicScope) {
        let key = (tape.to_owned(), auth_scope.to_owned());
        if self.topic_allows.len() == MAX_TAPES
            && !self.topic_allows.contains_key(&key)
            && let Some(oldest) = self
                .topic_allows
                .iter()
                .min_by_key(|(_, allows)| allows.sequence)
                .map(|(k, _)| k.clone())
        {
            self.topic_allows.remove(&oldest);
        }
        self.grant_sequence += 1;
        let grants = self.topic_allows.entry(key).or_insert_with(|| TopicAllows {
            auth_scope: auth_scope.to_owned(),
            sequence: self.grant_sequence,
            scopes: VecDeque::new(),
        });
        grants.sequence = self.grant_sequence;
        if !grants.scopes.contains(&scope) {
            if grants.scopes.len() == MAX_SCOPES {
                grants.scopes.pop_front();
            }
            grants.scopes.push_back(scope);
        }
    }

    pub(super) fn has_grants_for_tape(&self, tape: &str) -> bool {
        self.topic_allows.keys().any(|(t, _)| t == tape)
    }

    pub(super) fn remove_tape_grants(&mut self, tape: &str) {
        self.topic_allows.retain(|(t, _), _| t != tape);
    }

    pub(super) fn revoke_shared_telegram_grants(&mut self) {
        self.topic_allows
            .retain(|_, allows| !allows.auth_scope.starts_with("owner:tg:"));
    }

    pub(super) fn revoke_channel_grants(&mut self, conversation: &str) {
        let shared_scope = if conversation == crate::desktop::DESKTOP_TAPE {
            Some("owner:desktop".to_owned())
        } else {
            crate::channels::chat_id(conversation)
                .filter(|&uid| uid > 0)
                .map(|uid| format!("owner:tg:{uid}"))
        };
        self.topic_allows.retain(|_, allows| {
            allows.auth_scope != conversation
                && shared_scope
                    .as_deref()
                    .is_none_or(|scope| allows.auth_scope != scope)
        });
    }

    pub(super) fn allows(
        &self,
        tape: &str,
        auth_scope: &str,
        matches: impl FnMut(&TopicScope) -> bool,
    ) -> bool {
        self.topic_allows
            .get(&(tape.to_owned(), auth_scope.to_owned()))
            .is_some_and(|grants| grants.scopes.iter().any(matches))
    }

    /// Checks the tape's MCP grants in the current authorization scope.
    pub(super) fn allows_mcp_site(
        &self,
        tape: &str,
        auth_scope: &str,
        server: &str,
        site: &str,
    ) -> bool {
        self.topic_allows
            .get(&(tape.to_owned(), auth_scope.to_owned()))
            .is_some_and(|grants| {
                grants.scopes.iter().any(|scope| {
                    matches!(scope, TopicScope::McpSite(scope)
                    if scope.server == server && cortana_mcp::site_matches(site, &scope.site))
                })
            })
    }
}
