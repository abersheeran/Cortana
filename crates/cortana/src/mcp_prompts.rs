//! MCP approvals, notices, and prompt arguments for the owner, over the same channels as
//! Claude Code prompts.

use async_trait::async_trait;
use cortana_channel_telegram::{Prompt, Reply};
use cortana_core::{BoxError, RunContext};
use cortana_mcp::{Approval, ApprovalRequest, Owner, ResourceTarget, Warning};

use crate::{
    app::Ask,
    claude_prompts::{
        ApprovalChoice, ApprovalOptions, Destination, Owners, button, close,
        format::{BODY_LIMIT, Body, Format},
        html_approval, terminal_approval, unavailable,
    },
    prompt_surface::PromptContext,
    terminal,
};

/// Characters of compact JSON arguments shown on an approval card.
const ARGUMENT_CHARS: usize = 1_500;
const TELEGRAM_HINT: &str = "回复这条消息：拒绝，并告诉 Cortana 应该怎么做。";
const TERMINAL_HINT: &str = "输入选项编号；或者输入文字，表示拒绝并告诉 Cortana 应该怎么做。";

#[async_trait]
impl Owner for Owners {
    async fn approve(&self, run: &RunContext, request: &ApprovalRequest<'_>) -> Approval {
        let options = request
            .target
            .site
            .map_or(ApprovalOptions::Always, ApprovalOptions::Site);
        let context = self.prompt_context(run).await;
        let decision = match self.destination(run) {
            Some(Destination::Html(surface)) => {
                let body = card(Format::Html, &context, request);
                html_approval(surface, &body, TELEGRAM_HINT, options, &context).await
            }
            Some(Destination::Terminal(terminal)) => {
                terminal_approval(
                    terminal,
                    card(Format::Plain, &context, request),
                    TERMINAL_HINT,
                    options,
                )
                .await
            }
            None => return Approval::Deny(Some(unavailable(run))),
        };
        match decision {
            Ok(decision) => approval(decision),
            Err(error) => Approval::Deny(Some(format!(
                "Could not ask the owner for approval ({error})."
            ))),
        }
    }

    /// Sends `text` to the origin conversation. The MCP crate logs a failure.
    async fn notify(&self, run: &RunContext, text: &str) -> Result<(), BoxError> {
        match self.destination(run) {
            Some(Destination::Html(surface)) => {
                surface.notice(text, &self.prompt_context(run).await).await
            }
            Some(Destination::Terminal(_)) => terminal::print_message(text),
            None => Err(unavailable(run).into()),
        }
    }
}

#[async_trait]
impl Ask for Owners {
    async fn ask(
        &self,
        tape: &str,
        question: &str,
        context: &PromptContext,
    ) -> Result<Option<String>, BoxError> {
        match self.reach(tape) {
            Some(Destination::Html(surface)) => {
                let mut text = question.to_owned();
                if let Some(title) = &context.topic_title {
                    text.push_str(&format!("\n话题：{title}"));
                }
                let body = Format::Html.excerpt(&text, BODY_LIMIT);
                let prompt = Prompt {
                    html: body.clone(),
                    buttons: vec![vec![button("取消", "cancel")]],
                };
                let mut asking = surface
                    .ask(&prompt, "回复这条消息填写，或点「取消」。", context)
                    .await?;
                let answer = loop {
                    match asking.reply().await? {
                        Reply::Text(text) => break Some(text),
                        Reply::Button(data) if data == "cancel" => break None,
                        Reply::Button(_) => continue,
                    }
                };
                let outcome = answer
                    .as_ref()
                    .map_or_else(|| "已取消".to_owned(), |text| format!("已填写：{text}"));
                close(asking, &body, &outcome).await;
                Ok(answer)
            }
            Some(Destination::Terminal(terminal)) => {
                let line = terminal
                    .ask(&format!("{question}\n输入参数值；空行取消。"))
                    .await?;
                Ok(Some(line).filter(|line| !line.trim().is_empty()))
            }
            None => Err(format!(
                "No owner prompt channel is available for {}.",
                crate::channels::origin_name(tape)
            )
            .into()),
        }
    }
}

fn approval(decision: ApprovalChoice<'_>) -> Approval {
    match decision {
        ApprovalChoice::Allow => Approval::Allow,
        ApprovalChoice::AllowAlways => Approval::AllowAlways,
        ApprovalChoice::AllowSite(_) => Approval::AllowSite,
        ApprovalChoice::Deny(reason) => Approval::Deny(reason),
    }
}

/// The approval card for a tool call or resource read. Every server-supplied string is
/// escaped for HTML.
fn card(format: Format, context: &PromptContext, request: &ApprovalRequest<'_>) -> String {
    if let Some(resource) = &request.target.resource {
        return resource_card(format, context, request, resource);
    }
    let mut body = Body::start(format, "MCP 工具请求");
    body.topic(context);
    body.line(&server_line(request), 400);
    let target = &request.target;
    let description = one_line(target.description);
    let tool = if description.is_empty() {
        format!("工具：{}", target.name)
    } else {
        format!("工具：{} — {description}", target.name)
    };
    body.line(&tool, 700);
    if let Some(site) = target.site {
        body.line(&format!("网站：{site}"), 400);
        if let Some(page) = target.page {
            body.line(&format!("当前页面：{page}"), 500);
        }
    }
    for warning in target.warnings() {
        body.line(
            match warning {
                Warning::Destructive => "⚠ 可能修改外部数据",
                Warning::OpenWorld => "⚠ 会访问外部网络",
            },
            100,
        );
    }
    body.line("参数：", 20);
    body.code(
        &clip(&target.arguments.to_string(), ARGUMENT_CHARS),
        BODY_LIMIT,
    );
    body.text
}

/// The card for a resource read: the URI, the template that keys "always allow", and the
/// declared size with a warning when the text will likely be truncated.
fn resource_card(
    format: Format,
    context: &PromptContext,
    request: &ApprovalRequest<'_>,
    resource: &ResourceTarget<'_>,
) -> String {
    let mut body = Body::start(format, "MCP 资源读取请求");
    body.topic(context);
    body.line(&server_line(request), 400);
    body.line(&format!("资源：{}", resource.uri), 1_200);
    if let Some(template) = resource.template {
        body.line(&format!("模板：{template}"), 1_200);
    }
    if let Some(size) = resource.size_text() {
        body.line(&format!("大小：~{size}"), 100);
        if resource.truncated {
            body.line(&format!("⚠ 预计 {size}，将被截断"), 100);
        }
    }
    body.text
}

fn server_line(request: &ApprovalRequest<'_>) -> String {
    match request.server_description.map(one_line) {
        Some(description) if !description.is_empty() => {
            format!("服务器：{}（{description}）", request.server)
        }
        _ => format!("服务器：{}", request.server),
    }
}

/// `text` on one line with whitespace runs collapsed.
pub(super) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At most `limit` characters of `text`, ending with `…` when cut.
pub(super) fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut clipped = text.chars().take(limit - 1).collect::<String>();
    clipped.push('…');
    clipped
}

#[cfg(test)]
#[path = "mcp_prompts_tests.rs"]
mod tests;
