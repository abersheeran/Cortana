//! MCP approvals, notices, and prompt arguments for the owner, over the same channels as
//! Claude Code prompts.

use async_trait::async_trait;
use cortana_channel_telegram::{Prompt, Reply};
use cortana_core::{BoxError, RunContext, ToolContext};
use cortana_mcp::{
    Approval, ApprovalRequest, DeferredApproval, Owner, ResourceTarget, SiteActionReview, Target,
    Warning,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    app::Ask,
    approvals::{Card, Key, McpSiteTopicScope, Pending, TopicScope},
    claude_prompts::{
        ApprovalChoice, ApprovalOptions, Destination, Owners, button,
        format::{BODY_LIMIT, Body, Format},
        html_approval_with, terminal_approval, unavailable,
    },
    policy::{BROWSER_REVIEW_FAILED, review_browser_action},
    prompt_surface::PromptContext,
    terminal,
};

/// Characters of compact JSON arguments shown on an approval card.
const ARGUMENT_CHARS: usize = 1_500;
const TELEGRAM_HINT: &str = "回复这条消息：拒绝，并告诉 Cortana 应该怎么做。";
const TERMINAL_HINT: &str = "输入选项编号；或者输入文字，表示拒绝并告诉 Cortana 应该怎么做。";

#[async_trait]
impl Owner for Owners {
    fn is_site_allowed(&self, run: &RunContext, server: &str, site: &str) -> bool {
        self.is_run_authorized_sync(run)
            && self
                .app()
                .is_some_and(|app| app.approvals.mcp_site_allowed(run, server, site))
    }

    async fn review_site_action(
        &self,
        ctx: &ToolContext,
        server: &str,
        target: &Target<'_>,
    ) -> SiteActionReview {
        let Some(judge) = self.browser_judge() else {
            return SiteActionReview::Ask {
                reason: Some(BROWSER_REVIEW_FAILED.into()),
            };
        };
        review_browser_action(judge, ctx, server, target).await
    }

    async fn approve(&self, run: &RunContext, request: &ApprovalRequest<'_>) -> Approval {
        let (options, topic_scope) = approval_options(request);
        let context = self.prompt_context(run).await;
        let decision = match self.resolve_destination_with_channel(run).await {
            Some((channel, Destination::Html(surface))) => {
                let body = card(Format::Html, request, topic_scope.as_ref());
                if let Some(app) = self.app() {
                    let (key, summary) = approval_key(request);
                    let card = Card {
                        key,
                        summary,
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
                        }) => Approval::Pending(DeferredApproval {
                            id,
                            decision,
                            result,
                        }),
                        Ok(Pending::Existing(id)) => Approval::AlreadyPending { id },
                        Err(error) => Approval::Deny(Some(error)),
                    };
                }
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
            Some((channel, Destination::Terminal(terminal))) => {
                let _wait = self.blocking_approval_guard(run);
                terminal_approval(
                    terminal,
                    card(Format::Plain, request, topic_scope.as_ref()),
                    TERMINAL_HINT,
                    options,
                )
                .await
                .inspect(|choice| self.record_topic_choice(run, &channel, choice, topic_scope))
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
        match self.resolve_destination(run).await {
            Some(Destination::Html(surface)) => surface.notice(text).await,
            Some(Destination::Terminal(_)) => terminal::print_message(text),
            None => Err(unavailable(run).into()),
        }
    }
}

fn approval_options(request: &ApprovalRequest<'_>) -> (ApprovalOptions, Option<TopicScope>) {
    if !request.can_remember {
        (ApprovalOptions::Once, None)
    } else if !request.sites {
        (ApprovalOptions::Always, None)
    } else if let Some(site) = request.target.site {
        (
            ApprovalOptions::Site(site.to_owned()),
            Some(TopicScope::McpSite(McpSiteTopicScope {
                server: request.server.to_owned(),
                site: site.to_owned(),
            })),
        )
    } else {
        (ApprovalOptions::Once, None)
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
        self.ask_in_thread(tape, None, question, context).await
    }

    async fn ask_in_thread(
        &self,
        tape: &str,
        thread: Option<&str>,
        question: &str,
        context: &PromptContext,
    ) -> Result<Option<String>, BoxError> {
        match self.reach(tape) {
            Some(Destination::Html(surface)) => {
                let mut auth = self.blocking_prompt_auth(None, &surface, thread).await;
                let body = Format::Html.excerpt(question, BODY_LIMIT);
                let prompt = Prompt {
                    html: body.clone(),
                    buttons: vec![vec![button("取消", "cancel")]],
                };
                let mut asking = auth
                    .ask(
                        surface,
                        &prompt,
                        "回复这条消息填写，或点「取消」。",
                        context,
                    )
                    .await?;
                let answer = loop {
                    match auth.next_reply(&mut asking).await? {
                        Reply::Text(text) => break Some(text),
                        Reply::Button(data) if data == "cancel" => break None,
                        Reply::Button(_) => continue,
                    }
                };
                if let Err(error) = auth.verify().await {
                    drop(asking);
                    return Err(error);
                }
                let outcome = answer
                    .as_ref()
                    .map_or_else(|| "已取消".to_owned(), |text| format!("已填写：{text}"));
                auth.close(asking, &body, &outcome).await?;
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

fn approval(decision: ApprovalChoice) -> Approval {
    match decision {
        ApprovalChoice::Allow | ApprovalChoice::AllowTopic => Approval::Allow,
        ApprovalChoice::AllowAlways => Approval::AllowAlways,
        ApprovalChoice::AllowSite(_) => Approval::AllowSite,
        ApprovalChoice::Deny(reason) => Approval::Deny(reason),
    }
}

fn approval_key(request: &ApprovalRequest<'_>) -> (Key, String) {
    let server = request.server.to_owned();
    let target = &request.target;
    if let Some(resource) = target.resource {
        let uri = resource.uri.to_owned();
        let summary = format!("mcp_read {server}: {}", clip(&uri, 400));
        (Key::McpResource { server, uri }, summary)
    } else {
        let tool = target.name.to_owned();
        let summary = format!("MCP tool {server}__{}", clip(&tool, 240));
        let key = Key::McpTool {
            server,
            tool,
            site: target.site.map(str::to_owned),
            page: target.page.map(str::to_owned),
            args_hash: Sha256::digest(target.arguments.to_string()).into(),
            can_remember: request.can_remember,
        };
        (key, summary)
    }
}

/// The approval card for a tool call or resource read. Every server-supplied string is
/// escaped for HTML.
fn card(format: Format, request: &ApprovalRequest<'_>, topic_scope: Option<&TopicScope>) -> String {
    if let Some(resource) = &request.target.resource {
        return resource_card(format, request, resource);
    }
    if request.sites {
        return site_card(format, request, topic_scope);
    }
    let mut body = Body::start(format, "MCP 工具请求");
    body.line(&server_line(request), 400);
    approval_reason(&mut body, request);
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
    if let Some(TopicScope::McpSite(scope)) = topic_scope {
        body.line(&scope.description(), 500);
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
    arguments_block(&mut body, target);
    body.text
}

fn site_card(
    format: Format,
    request: &ApprovalRequest<'_>,
    topic_scope: Option<&TopicScope>,
) -> String {
    let target = &request.target;
    let website_access = request.can_remember && target.site.is_some();
    let heading = match (request.can_remember, target.site) {
        (true, Some(_)) => "网站访问请求",
        (false, Some(_)) => "网站敏感操作确认",
        (_, None) => "浏览器操作确认",
    };
    let mut body = Body::start(format, heading);
    if website_access || !request.can_remember {
        if let Some(site) = target.site {
            body.line(&format!("网站：{site}"), 400);
        }
        if let Some(page) = target.page {
            body.line(&format!("当前页面：{page}"), 500);
        } else if let Some(url) = target_url(target) {
            body.line(&format!("目标地址：{url}"), 500);
        }
    }
    if request.can_remember {
        body.line(&server_line(request), 400);
        approval_reason(&mut body, request);
        if website_access && let Some(TopicScope::McpSite(scope)) = topic_scope {
            body.line(&scope.description(), 500);
        }
    } else {
        let fallback = if matches!(target.name, "browser_file_upload" | "browser_drop") {
            "向网页上传本地文件"
        } else {
            "规则要求每次询问"
        };
        reason_line(&mut body, request.reason, Some(fallback));
        body.line(&server_line(request), 400);
    }
    if !website_access || !is_pure_url_visit(target) {
        arguments_block(&mut body, target);
    }
    body.text
}

fn target_url<'a>(target: &Target<'a>) -> Option<&'a str> {
    target
        .arguments
        .get("url")?
        .as_str()
        .filter(|url| !url.is_empty())
}

fn is_pure_url_visit(target: &Target<'_>) -> bool {
    let url_visit = target.name == "browser_navigate"
        || target.name == "browser_tabs"
            && target.arguments.get("action").and_then(Value::as_str) == Some("new");
    url_visit
        && target_url(target).is_some()
        && target.arguments.as_object().is_some_and(|args| {
            args.iter().all(|(key, value)| {
                matches!(key.as_str(), "url" | "action")
                    || match value {
                        Value::Null => true,
                        Value::String(value) => value.is_empty(),
                        Value::Array(value) => value.is_empty(),
                        Value::Object(value) => value.is_empty(),
                        _ => false,
                    }
            })
        })
}

fn arguments_block(body: &mut Body, target: &Target<'_>) {
    body.line("参数：", 20);
    body.code(
        &clip(&target.arguments.to_string(), ARGUMENT_CHARS),
        BODY_LIMIT,
    );
}

/// The card for a resource read: the URI, the template that keys "always allow", and the
/// declared size with a warning when the text will likely be truncated.
fn resource_card(
    format: Format,
    request: &ApprovalRequest<'_>,
    resource: &ResourceTarget<'_>,
) -> String {
    let mut body = Body::start(format, "MCP 资源读取请求");
    body.line(&server_line(request), 400);
    approval_reason(&mut body, request);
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

fn approval_reason(body: &mut Body, request: &ApprovalRequest<'_>) {
    reason_line(
        body,
        request.reason,
        (!request.can_remember).then_some("规则要求每次询问"),
    );
}

fn reason_line(body: &mut Body, reason: Option<&str>, fallback: Option<&str>) {
    if let Some(reason) = reason.map(one_line).filter(|reason| !reason.is_empty()) {
        const REASON_CHARS: usize = 240;
        body.line(
            &clip(&format!("原因：{reason}"), REASON_CHARS),
            REASON_CHARS * 4,
        );
    } else if let Some(fallback) = fallback {
        body.line(&format!("原因：{fallback}"), 100);
    }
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
