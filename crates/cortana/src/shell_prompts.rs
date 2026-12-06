//! Shell approvals in the conversation where the command originated.

use std::sync::Arc;

use async_trait::async_trait;
use cortana_core::{RunContext, ToolContext};
use cortana_live::is_task;
use cortana_shell::{ApprovalRequest, Approver, Authorization, DeferredApproval};

use crate::policy::{
    ApprovalMode, ShellPolicy, Verdict, hidden_path, hides_command_text, shell::CommandLine,
};

use crate::approvals::{Card, Key, Pending, ShellTopicScope, TopicScope, topic_options};
use crate::claude_prompts::{
    ApprovalChoice, Destination, Owners,
    format::{BODY_LIMIT, Body, Format},
    html_approval_with, terminal_approval, unavailable,
};

const TELEGRAM_HINT: &str = "回复这条消息：拒绝，并告诉 Cortana 应该怎么做。";
const TERMINAL_HINT: &str = "输入选项编号；或者输入文字，表示拒绝并告诉 Cortana 应该怎么做。";

pub(crate) struct ShellAuthorizer {
    pub(crate) owners: Arc<Owners>,
    pub(crate) policy: ShellPolicy,
}

#[async_trait]
impl Approver for ShellAuthorizer {
    async fn authorize(&self, ctx: &ToolContext, request: &ApprovalRequest<'_>) -> Authorization {
        let owners = &self.owners;
        if !owners.is_run_authorized(&ctx.run).await {
            return Authorization::Deny {
                reason: Some(
                    "Telegram access is no longer authorized for this conversation.".into(),
                ),
                auto: None,
            };
        }
        let (verdict, auto) = self
            .policy
            .authorize(ctx, request, |line| {
                owners
                    .app()
                    .is_some_and(|app| app.approvals.shell_allowed(&ctx.run, request.cwd, line))
            })
            .await;
        if !owners.is_run_authorized(&ctx.run).await {
            return Authorization::Deny {
                reason: Some(
                    "Telegram access is no longer authorized for this conversation.".into(),
                ),
                auto,
            };
        }
        match verdict {
            Verdict::Allow(basis) => Authorization::Allow { basis, auto },
            Verdict::Ask { reason, once } => {
                let scope = if once {
                    None
                } else {
                    let (cwd, command) = (request.cwd.to_owned(), request.command.to_owned());
                    tokio::task::spawn_blocking(move || {
                        ShellTopicScope::for_command(&cwd, &CommandLine::parse(&command))
                    })
                    .await
                    .ok()
                    .flatten()
                };
                owners
                    .ask_shell(
                        &ctx.run,
                        request,
                        &reason,
                        scope,
                        self.policy.mode == ApprovalMode::Auto,
                        auto,
                    )
                    .await
            }
        }
    }
}

impl Owners {
    async fn ask_shell(
        &self,
        run: &RunContext,
        request: &ApprovalRequest<'_>,
        reason: &str,
        mut scope: Option<ShellTopicScope>,
        deferred: bool,
        auto: Option<&'static str>,
    ) -> Authorization {
        let deny = |reason| Authorization::Deny {
            reason: Some(reason),
            auto,
        };
        let Some((channel, destination)) = self.resolve_destination_with_channel(run).await else {
            return deny(unavailable(run));
        };
        let format = match destination {
            Destination::Html(_) => Format::Html,
            Destination::Terminal(_) => Format::Plain,
        };
        let context = self.prompt_context(run).await;
        let body = match card(format, run, request, reason, scope.as_ref()) {
            Ok(body) => body,
            Err(_) if scope.is_some() => {
                scope = None;
                match card(format, run, request, reason, None) {
                    Ok(body) => body,
                    Err(reason) => return deny(reason),
                }
            }
            Err(reason) => return deny(reason),
        };
        let options = topic_options(scope.as_ref());
        let topic_scope = scope.map(TopicScope::Shell);
        let decision = match destination {
            Destination::Html(surface) if deferred => {
                let Some(app) = self.app() else {
                    return deny(unavailable(run));
                };
                let card = Card {
                    key: Key::Shell {
                        cwd: request.cwd.to_owned(),
                        command: request.command.to_owned(),
                    },
                    summary: format!(
                        "shell in {}: {}",
                        Format::Plain.excerpt(&request.cwd.to_string_lossy(), 240),
                        Format::Plain.excerpt(&request.command.replace('\n', " "), 240)
                    ),
                    surface,
                    body,
                    hint: TELEGRAM_HINT,
                    options,
                    topic_scope,
                    context,
                };
                return match app.approvals.request(&app, run, card).await {
                    Ok(Pending::New {
                        id,
                        decision,
                        result,
                    }) => Authorization::Pending {
                        deferred: DeferredApproval {
                            id,
                            decision,
                            result,
                        },
                        auto,
                    },
                    Ok(Pending::Existing(id)) => Authorization::AlreadyPending { id },
                    Err(error) => deny(error),
                };
            }
            Destination::Html(surface) => {
                let _wait = self.blocking_approval_guard(run);
                html_approval_with(
                    self,
                    run,
                    surface,
                    &body,
                    TELEGRAM_HINT,
                    options,
                    &context,
                    |choice| {
                        self.record_topic_choice(run, &channel, choice, topic_scope);
                    },
                )
                .await
            }
            Destination::Terminal(terminal) => {
                let _wait = self.blocking_approval_guard(run);
                let decision = terminal_approval(terminal, body, TERMINAL_HINT, options).await;
                if let Ok(choice) = &decision {
                    self.record_topic_choice(run, &channel, choice, topic_scope);
                }
                decision
            }
        };
        match decision {
            Ok(decision) => approval(decision, auto),
            Err(error) => deny(format!("Could not ask the owner for approval ({error}).")),
        }
    }
}

fn approval(decision: ApprovalChoice, auto: Option<&'static str>) -> Authorization {
    match decision {
        ApprovalChoice::Allow | ApprovalChoice::AllowTopic => Authorization::Allow {
            basis: "owner",
            auto,
        },
        ApprovalChoice::Deny(reason) => Authorization::Deny { reason, auto },
        ApprovalChoice::AllowAlways | ApprovalChoice::AllowSite(_) => {
            Authorization::Deny { reason: None, auto }
        }
    }
}

fn card(
    format: Format,
    run: &RunContext,
    request: &ApprovalRequest<'_>,
    reason: &str,
    scope: Option<&ShellTopicScope>,
) -> Result<String, String> {
    let mut body = Body::start(format, "Shell 命令请求");
    if is_task(run) {
        body.line("来源：后台任务", 80);
    }
    let after_heading = body.text.len();
    let Some(cwd) = request.cwd.to_str() else {
        return Err("The working directory cannot be shown verbatim for approval.".into());
    };
    if hidden_path(request.cwd) || hides_command_text(request.command) {
        return Err("The command or working directory contains control characters that cannot be shown verbatim for approval.".into());
    }
    if !body.line_whole(&format!("目录：{cwd}")) {
        return Err("The working directory is too long to show in full for approval.".into());
    }
    let timeout = format!("超时：{} 秒", request.timeout.as_secs());
    if !body.line_whole(&timeout)
        || scope.is_some_and(|scope| !body.line_whole(&scope.description()))
        || !body.code_whole(&request.command.replace('\r', "\\r"))
    {
        return Err(format!(
            "The command is too long to show the owner in full for approval ({} bytes). Split it into shorter commands.",
            request.command.len()
        ));
    }
    let space = BODY_LIMIT.saturating_sub(body.text.len() + 1);
    let line = format.excerpt(&format!("原因：{reason}"), space.min(900));
    if !line.is_empty() {
        body.text.insert_str(after_heading, &format!("\n{line}"));
    }
    Ok(body.text)
}

#[cfg(test)]
#[path = "shell_prompts_tests.rs"]
mod tests;
