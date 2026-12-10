mod config_diff;
mod judge;
mod owner_context;
mod paths;
mod rules;
pub(crate) mod shell;

use std::path::Path;

use cortana_core::{ToolContext, ToolError};
use cortana_files::{ApprovalRequest, FileAction, FileSnapshot};
use serde::Deserialize;

pub(crate) use judge::{
    AutoJudge, BROWSER_REVIEW_FAILED, JUDGE_CHOICES, decide_browser as review_browser_action,
};
pub(crate) use paths::{LocalPaths, hidden_path, hides_command_text, same, under};
pub(crate) use rules::{FilePattern, FileRules, ShellRules};

use paths::PathClass;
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
            topic().then_some(Self::Allow("owner_topic"))
        }
    }
}

#[derive(Clone)]
pub(crate) struct LocalPolicy {
    pub(crate) paths: LocalPaths,
    pub(crate) file_mode: ApprovalMode,
    pub(crate) file_rules: FileRules,
    pub(crate) files_enabled: bool,
}

impl LocalPolicy {
    pub(crate) fn send_deferred(&self) -> bool {
        !self.files_enabled || self.file_mode == ApprovalMode::Auto
    }

    pub(crate) async fn file(
        &self,
        request: &ApprovalRequest<'_>,
        topic: impl FnOnce() -> bool,
    ) -> Result<(Verdict, Option<FileSnapshot>), ToolError> {
        if self.file_mode == ApprovalMode::Allow {
            return Ok((Verdict::Allow("allow_all"), None));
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
            return Verdict::Allow("allow_all");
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
    pub(crate) async fn authorize(
        &self,
        ctx: &ToolContext,
        request: &cortana_shell::ApprovalRequest<'_>,
        topic: impl FnOnce(&CommandLine<'_>) -> bool,
    ) -> (Verdict, Option<&'static str>) {
        if self.mode == ApprovalMode::Allow {
            return (Verdict::Allow("allow_all"), None);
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
        let (auto, escalation) = judge::decide(judge, ctx, &cwd.to_string_lossy(), command).await;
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
