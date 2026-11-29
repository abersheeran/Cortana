//! Shell approvals in the conversation where the command originated.

use async_trait::async_trait;
use cortana_core::RunContext;
use cortana_live::is_task;
use cortana_shell::{
    Approval, ApprovalRequest, Approver, DeferredApproval, Escalation, sanitize_review_reason,
};

use crate::approvals::{Card, Key, Pending};
use crate::claude_prompts::{
    ApprovalChoice, ApprovalOptions, Destination, Owners,
    format::{BODY_LIMIT, Body, Format},
    html_approval, terminal_approval, unavailable,
};

const TELEGRAM_HINT: &str = "回复这条消息：拒绝，并告诉 Cortana 应该怎么做。";
const TERMINAL_HINT: &str = "输入选项编号；或者输入文字，表示拒绝并告诉 Cortana 应该怎么做。";

#[async_trait]
impl Approver for Owners {
    async fn approve(&self, run: &RunContext, request: &ApprovalRequest<'_>) -> Approval {
        let Some(destination) = self.destination(run) else {
            return Approval::Deny(Some(unavailable(run)));
        };
        let format = match destination {
            Destination::Html(_) => Format::Html,
            Destination::Terminal(_) => Format::Plain,
        };
        let context = self.prompt_context(run).await;
        let body = match card(format, run, request) {
            Ok(body) => body,
            Err(reason) => return Approval::Deny(Some(reason)),
        };
        let options = ApprovalOptions::Once;
        let decision = match destination {
            Destination::Html(surface) if request.auto => {
                let Some(app) = self.app() else {
                    return Approval::Deny(Some(unavailable(run)));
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
                    context,
                };
                return match app.approvals.request(&app, run, card).await {
                    Ok(Pending::New {
                        id,
                        decision,
                        result,
                    }) => Approval::Pending(DeferredApproval {
                        id,
                        decision,
                        result,
                    }),
                    Ok(Pending::Existing(id)) => Approval::AlreadyPending { id },
                    Err(error) => Approval::Deny(Some(error)),
                };
            }
            Destination::Html(surface) => {
                html_approval(surface, &body, TELEGRAM_HINT, options, &context).await
            }
            Destination::Terminal(terminal) => {
                terminal_approval(terminal, body, TERMINAL_HINT, options).await
            }
        };
        match decision {
            Ok(decision) => approval(decision),
            Err(error) => Approval::Deny(Some(format!(
                "Could not ask the owner for approval ({error})."
            ))),
        }
    }
}

fn approval(decision: ApprovalChoice<'_>) -> Approval {
    match decision {
        ApprovalChoice::Allow => Approval::Allow,
        ApprovalChoice::Deny(reason) => Approval::Deny(reason),
        ApprovalChoice::AllowAlways | ApprovalChoice::AllowSite(_) => Approval::Deny(None),
    }
}

fn card(format: Format, run: &RunContext, request: &ApprovalRequest<'_>) -> Result<String, String> {
    let mut body = Body::start(format, "Shell 命令请求");
    if is_task(run) {
        body.line("来源：后台任务", 80);
    }
    let after_heading = body.text.len();
    let Some(cwd) = request.cwd.to_str() else {
        return Err("The working directory cannot be shown verbatim for approval.".into());
    };
    if !body.line_whole(&format!("目录：{cwd}")) {
        return Err("The working directory is too long to show in full for approval.".into());
    }
    let timeout = format!("超时：{} 秒", request.timeout.as_secs());
    if !body.line_whole(&timeout) || !body.code_whole(request.command) {
        return Err(format!(
            "The command is too long to show the owner in full for approval ({} bytes). Split it into shorter commands.",
            request.command.len()
        ));
    }
    // A carriage return or ANSI escape can overwrite text in the terminal, and a bidirectional
    // control can show characters in a different order than the shell reads them.
    if [cwd, request.command]
        .into_iter()
        .any(|text| text.chars().any(hides_text))
    {
        return Err("The command or working directory contains control characters that cannot be shown verbatim for approval.".into());
    }
    if let Some(escalation) = &request.escalation {
        let line = match escalation {
            Escalation::Rule => "自动审批：命令不在自动批准范围内".into(),
            Escalation::Judge { reason } => reason
                .as_deref()
                .and_then(sanitize_review_reason)
                .map_or_else(
                    || "自动审批：判断模型认为需要你确认".into(),
                    |reason| format!("自动审批：{reason}"),
                ),
            Escalation::Failed => "自动审批：判断模型没有给出有效答复".into(),
        };
        let space = BODY_LIMIT.saturating_sub(body.text.len() + 1);
        let line = format.excerpt(&line, space.min(900));
        if !line.is_empty() {
            body.text.insert_str(after_heading, &format!("\n{line}"));
        }
    }
    Ok(body.text)
}

fn hides_text(ch: char) -> bool {
    (ch.is_control() && !matches!(ch, '\n' | '\t'))
        || matches!(
            ch,
            '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}'
        )
}

#[cfg(test)]
#[path = "shell_prompts_tests.rs"]
mod tests;
