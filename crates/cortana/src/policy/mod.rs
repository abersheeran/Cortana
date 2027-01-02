pub(crate) mod authorization;
mod claude_code;
mod config_diff;
mod judge;
pub(crate) mod owner_context;
mod paths;
mod rules;
mod secrets;
pub(crate) mod shell;

use std::path::Path;

use cortana_core::{ToolContext, ToolError};
use cortana_files::{ApprovalRequest, FileAction, FileSnapshot};
use serde::Deserialize;

pub(crate) use claude_code::{
    ClaudeCodePolicy, ClaudeDecision, ClaudeRequest, DenialLedger, REVOKED,
};
pub(crate) use judge::{
    AutoJudge, BROWSER_REVIEW_FAILED, JUDGE_CHOICES, LarkReplyReview,
    decide_browser as review_browser_action, decide_lark_reply as review_lark_reply,
    review_browser_script,
};
pub(crate) use owner_context::LarkReplyTarget;
#[cfg(windows)]
pub(crate) use paths::strip_root;
pub(crate) use paths::{
    LocalPaths, PathClass, hidden_path, hides_command_text, invisible, same, under,
};
pub(crate) use rules::{FilePattern, FileRules, ShellRules};
pub(crate) use secrets::{contains_secret, redact_secrets};

use shell::CommandLine;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ApprovalMode {
    #[default]
    Auto,
    Ask,
    Allow,
}

impl ApprovalMode {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Ask => "ask",
            Self::Allow => "allow",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Allow(&'static str),
    Ask { reason: String, once: bool },
}

impl Verdict {
    fn ask(reason: &str, once: bool) -> Self {
        Self::Ask {
            reason: reason.into(),
            once,
        }
    }

    fn rules(
        hard: Option<&str>,
        ask: impl FnOnce() -> bool,
        allow: impl FnOnce() -> bool,
        topic: impl FnOnce() -> bool,
        ask_reason: &str,
        allow_basis: &'static str,
    ) -> Option<Self> {
        if let Some(reason) = hard {
            Some(Self::ask(reason, true))
        } else if ask() {
            Some(Self::ask(ask_reason, true))
        } else if allow() {
            Some(Self::Allow(allow_basis))
        } else {
            topic().then_some(Self::Allow(
                authorization::AuthSource::CurrentTaskScope.basis(),
            ))
        }
    }
}

#[derive(Clone)]
pub(crate) struct LocalPolicy {
    pub(crate) paths: LocalPaths,
    pub(crate) file_mode: ApprovalMode,
    pub(crate) file_rules: FileRules,
    pub(crate) files_enabled: bool,
    pub(crate) bypass: bool,
}

impl LocalPolicy {
    /// Learning can only use preauthorized ordinary files, without prompting.
    pub(crate) fn learn_read(&self, display: &Path, resolved: &Path) -> Result<(), &'static str> {
        if !self.files_enabled {
            return Err("files disabled");
        }
        if hidden_path(display)
            || hidden_path(resolved)
            || self.paths.classify(display, resolved) != PathClass::Normal
        {
            return Err("protected file or hidden characters");
        }
        if self.bypass {
            return Ok(());
        }
        if self
            .file_rules
            .ask
            .iter()
            .any(|r| r.asks(display, resolved))
        {
            return Err("files.ask requires approval");
        }
        if self.file_mode == ApprovalMode::Ask
            && !self.file_rules.allow.iter().any(|r| r.allows(resolved))
        {
            return Err("not preauthorized");
        }
        Ok(())
    }

    pub(crate) fn send_deferred(&self) -> bool {
        !self.files_enabled || self.file_mode == ApprovalMode::Auto
    }

    pub(crate) async fn file(
        &self,
        request: &ApprovalRequest<'_>,
        topic: impl FnOnce() -> bool,
    ) -> Result<(Verdict, Option<FileSnapshot>), ToolError> {
        if self.file_mode == ApprovalMode::Allow {
            return Ok((
                Verdict::Allow(authorization::AuthSource::GlobalConfig.basis()),
                None,
            ));
        }

        let (display, resolved) = (request.display_path, request.resolved_path);
        let read = matches!(request.action, FileAction::Read { .. });
        let class = self.paths.classify(display, resolved);
        let mut hard = path_redline(class, display, resolved);
        let mut snapshot = None;
        if hard.is_none() && !read {
            match class {
                PathClass::OwnConfig if request.path_resolved => {
                    match config_diff::inspect(request).await? {
                        config_diff::ConfigEdit::Unchanged(before) => snapshot = Some(before),
                        config_diff::ConfigEdit::Credentials => {
                            hard = Some("修改或重定向 API Key/凭据")
                        }
                    }
                }
                PathClass::OwnCredentials => hard = Some("修改或重定向 API Key/凭据"),
                _ => {}
            }
        }

        let decision = self
            .path_rules(display, resolved, hard, topic)
            .unwrap_or_else(|| {
                if self.file_mode == ApprovalMode::Ask {
                    Verdict::ask("当前设置为每次询问", false)
                } else if class == PathClass::SystemOrPersistence && !read {
                    Verdict::ask("写入系统、持久化或关键配置路径", false)
                } else {
                    Verdict::Allow("auto")
                }
            });
        Ok((decision, snapshot))
    }

    pub(crate) fn send(
        &self,
        display: &Path,
        resolved: &Path,
        chat: i64,
        topic: impl FnOnce() -> bool,
    ) -> Verdict {
        let mode = if self.files_enabled {
            self.file_mode
        } else {
            ApprovalMode::Ask
        };
        if mode == ApprovalMode::Allow {
            return Verdict::Allow(authorization::AuthSource::GlobalConfig.basis());
        }
        let class = self.paths.classify(display, resolved);
        let hard = path_redline(class, display, resolved)
            .or_else(|| {
                matches!(class, PathClass::OwnConfig | PathClass::OwnCredentials)
                    .then_some("发送 Cortana 的 API Key 或凭据文件")
            })
            .or((chat < 0).then_some("文件将发送到群聊"));
        // Disabled file tools always require approval for delivery, including when
        // file allow rules were previously configured.
        if !self.files_enabled {
            return Verdict::ask(hard.unwrap_or("文件模块已停用"), true);
        }
        self.path_rules(display, resolved, hard, topic)
            .unwrap_or_else(|| {
                if mode == ApprovalMode::Ask {
                    Verdict::ask("当前设置为每次询问", false)
                } else {
                    Verdict::Allow("auto")
                }
            })
    }

    fn path_rules(
        &self,
        display: &Path,
        resolved: &Path,
        hard: Option<&str>,
        topic: impl FnOnce() -> bool,
    ) -> Option<Verdict> {
        Verdict::rules(
            hard,
            || {
                self.file_rules
                    .ask
                    .iter()
                    .any(|rule| rule.asks(display, resolved))
            },
            || {
                self.file_rules
                    .allow
                    .iter()
                    .any(|rule| rule.allows(resolved))
            },
            topic,
            "命中 files.ask 规则",
            "allow_rule",
        )
    }
}

fn path_redline(class: PathClass, display: &Path, resolved: &Path) -> Option<&'static str> {
    if hidden_path(display) || hidden_path(resolved) {
        Some("路径包含无法原样显示的字符")
    } else if class == PathClass::SensitiveCredential {
        Some("访问敏感凭据或私密库")
    } else {
        None
    }
}

pub(crate) struct ShellPolicy {
    pub(crate) local: LocalPolicy,
    pub(crate) mode: ApprovalMode,
    pub(crate) rules: ShellRules,
    pub(crate) judge: Option<AutoJudge>,
    pub(crate) rg_configured: bool,
}

impl ShellPolicy {
    // Windows grants bind the complete command and its working directory.
    // A zsh command prefix is not a PowerShell security boundary.
    fn authorize_powershell(
        &self,
        cwd: &Path,
        command: &str,
        topic: impl FnOnce(&CommandLine<'_>) -> bool,
    ) -> Verdict {
        if hidden_path(cwd) || hides_command_text(command) {
            return Verdict::ask("命令或目录包含无法原样显示的字符", true);
        }
        #[cfg(windows)]
        let resolved_cwd = match cortana_platform::resolve_local_dir_no_network(cwd) {
            Ok(path) => path,
            #[cfg(test)]
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => paths::lexical(cwd),
            Err(_) => return Verdict::ask("工作目录必须是本机目录", true),
        };
        #[cfg(unix)]
        let resolved_cwd = cortana_files::resolve(cwd).unwrap_or_else(|_| paths::lexical(cwd));
        if hidden_path(&resolved_cwd) {
            return Verdict::ask("命令或目录包含无法原样显示的字符", true);
        }
        if self.local.paths.classify(cwd, &resolved_cwd) == PathClass::SensitiveCredential {
            return Verdict::ask("访问敏感凭据或私密库", true);
        }

        let trimmed = command.trim();
        let matches = |entries: &[String]| {
            !trimmed.is_empty() && entries.iter().any(|entry| entry.trim() == trimmed)
        };
        if matches(&self.rules.ask) {
            Verdict::ask("Windows PowerShell 命令需要单次确认", true)
        } else if matches(&self.rules.allow) {
            Verdict::Allow("allow_list")
        } else if topic(&CommandLine::parse(command)) {
            Verdict::Allow("owner_topic")
        } else {
            Verdict::ask("Windows PowerShell 命令需要确认", false)
        }
    }

    /// Apply deterministic rules before forwarding owner and task sources for a blind review.
    pub(crate) async fn authorize(
        &self,
        ctx: &ToolContext,
        request: &cortana_shell::ApprovalRequest<'_>,
        task_origin: Option<&cortana_core::Tape>,
        owners: &crate::claude_prompts::Owners,
        topic: impl FnOnce(&CommandLine<'_>) -> bool,
    ) -> (Verdict, Option<&'static str>) {
        if self.mode == ApprovalMode::Allow {
            return (
                Verdict::Allow(authorization::AuthSource::GlobalConfig.basis()),
                None,
            );
        }
        if cfg!(windows) {
            return (
                self.authorize_powershell(request.cwd, request.command, topic),
                None,
            );
        }
        let (cwd, command) = (request.cwd, request.command);
        let line = CommandLine::parse(command);
        let redlines = line.check_redlines(&self.local.paths, cwd);
        if let Some(verdict) = Verdict::rules(
            redlines.err(),
            || self.rules.asks(command, &line),
            || self.rules.allows(command, &line),
            || topic(&line),
            "命中 shell.ask 规则",
            "allow_list",
        ) {
            let auto = (self.mode == ApprovalMode::Auto
                && matches!(&verdict, Verdict::Ask { once: true, .. }))
            .then_some("rule");
            return (verdict, auto);
        }
        let Some(judge) = &self.judge else {
            return (Verdict::ask("当前设置为每次询问", false), None);
        };
        if redlines == Ok(true) && line.routine(&self.local.paths, cwd, self.rg_configured) {
            return (Verdict::Allow("auto"), Some("routine"));
        }
        let (auto, escalation) = judge::decide(
            judge,
            ctx,
            &cwd.to_string_lossy(),
            command,
            task_origin,
            owners,
        )
        .await;
        let verdict = match escalation {
            Some(judge::Escalation::Judge { reason }) => Verdict::Ask {
                reason: reason.unwrap_or_else(|| "判断模型认为需要你确认".into()),
                once: false,
            },
            Some(judge::Escalation::Failed) => Verdict::ask("判断模型没有给出有效答复", false),
            None => Verdict::Allow("auto"),
        };
        (verdict, Some(auto))
    }
}

#[cfg(test)]
mod tests;
