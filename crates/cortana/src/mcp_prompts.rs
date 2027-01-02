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
    policy::{BROWSER_REVIEW_FAILED, authorization, review_browser_action, review_browser_script},
    prompt_surface::PromptContext,
    terminal,
};

/// Characters of compact JSON arguments shown on an approval card.
const ARGUMENT_CHARS: usize = 1_500;
const TELEGRAM_HINT: &str = "等待你的选择。若要拒绝并补充说明，可直接回复这条消息。";
const TERMINAL_HINT: &str = "等待你的选择。请输入选项编号，或输入文字拒绝并补充说明。";

impl Owners {
    // Never share a decision between actions, even on the same tab. Both
    // network and live DOM requests require an explicit one-shot reply.
    async fn browser_once(
        &self,
        run: &RunContext,
        body: impl FnOnce(Format) -> String,
    ) -> Option<ApprovalChoice> {
        let _wait = self.blocking_approval_guard(run);
        match self.resolve_destination(run).await? {
            Destination::Html(surface) => {
                let context = self.prompt_context(run).await;
                html_approval_with(
                    self,
                    run,
                    surface,
                    &body(Format::Html),
                    TELEGRAM_HINT,
                    ApprovalOptions::Once,
                    &context,
                    |_| {},
                )
                .await
                .ok()
            }
            Destination::Terminal(terminal) => terminal_approval(
                terminal,
                body(Format::Plain),
                TERMINAL_HINT,
                ApprovalOptions::Once,
            )
            .await
            .ok(),
        }
    }

    async fn script_refused(
        &self,
        run: &RunContext,
        denials: &[crate::approvals::DenialKey],
    ) -> bool {
        for key in denials {
            if self.active_denial(run, key).await.is_some() {
                return true;
            }
        }
        false
    }

    fn is_peekaboo_server(&self, name: &str) -> bool {
        name.to_ascii_lowercase().contains("peekaboo")
            || self
                .peekaboo
                .get()
                .is_some_and(|names| names.iter().any(|n| n == name))
    }
}

#[async_trait]
impl Owner for Owners {
    fn is_subagent(&self, run: &RunContext) -> bool {
        cortana_subagent::is_subagent(run)
    }
    fn use_isolated_browser(&self, run: &RunContext) -> bool {
        cortana_subagent::is_subagent(run)
            && cortana_subagent::subagent_browser_mode(run)
                == cortana_subagent::BrowserMode::Isolated
    }
    fn allows_subagent_server(&self, _name: &str) -> bool {
        // Subagents use scoped `macos_ui` (when assigned `allowed_windows`), never Peekaboo MCP.
        false
    }
    fn image_dir(&self, run: &RunContext) -> Option<std::path::PathBuf> {
        self.is_subagent(run)
            .then(|| {
                run.state
                    .get(cortana_subagent::SUBAGENT_SCRATCH_KEY)?
                    .as_str()
                    .map(|dir| std::path::Path::new(dir).join("mcp-images"))
            })
            .flatten()
    }
    async fn pre_authorize_gate(
        &self,
        ctx: &ToolContext,
        server: &str,
        _tool: &str,
        args: &serde_json::Map<String, Value>,
    ) -> Result<(), String> {
        if !self.is_run_authorized(&ctx.run).await {
            return Err("Authorization revoked.".into());
        }
        if !self.is_subagent(&ctx.run) && self.is_peekaboo_server(server) {
            crate::window::check_parent_peekaboo_conflict(&ctx.run, args)?;
        }
        Ok(())
    }
    async fn pre_call_gate(
        &self,
        ctx: &ToolContext,
        server: &str,
        tool: &str,
        args: &mut serde_json::Map<String, Value>,
    ) -> Result<(), String> {
        if !self.is_run_authorized(&ctx.run).await {
            return Err("Authorization revoked.".into());
        }
        let key = mcp_tool_key(
            server,
            tool,
            &Value::Object(args.clone()),
            None,
            None,
            false,
        )
        .denial_key();
        if let Some(reason) = self.active_denial(&ctx.run, &key).await {
            return Err(reason);
        }
        if !self.is_subagent(&ctx.run) && self.is_peekaboo_server(server) {
            crate::window::check_parent_peekaboo_conflict(&ctx.run, args)?;
        }
        Ok(())
    }
    fn post_call_observe(
        &self,
        _ctx: &ToolContext,
        _server: &str,
        _tool: &str,
        _args: &serde_json::Map<String, Value>,
        _text: Option<&str>,
    ) -> Result<(), String> {
        Ok(())
    }

    fn browser_group_label(&self, run: &RunContext) -> Option<String> {
        cortana_subagent::subagent_label(run)
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(|label| label.chars().take(80).collect())
            .or_else(|| cortana_live::task_id(run).map(|id| format!("任务 #{id}")))
    }

    fn tab_thread(&self, run: &RunContext) -> Option<String> {
        (!cortana_live::is_task(run) && !cortana_subagent::is_subagent(run))
            .then(|| cortana_live::thread(run).to_owned())
    }

    fn thread_key<'a>(&self, run: &'a RunContext) -> &'a str {
        cortana_live::thread(run)
    }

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
        if self.bypass() {
            if !self.is_run_authorized(&ctx.run).await {
                return SiteActionReview::Ask {
                    summary: None,
                    reason: None,
                };
            }
            let site_key = mcp_tool_key(
                server,
                target.name,
                target.arguments,
                target.site,
                target.page,
                true,
            )
            .denial_key();
            if self.active_denial(&ctx.run, &site_key).await.is_some() {
                return SiteActionReview::Ask {
                    summary: None,
                    reason: None,
                };
            }
            return SiteActionReview::Bypass;
        }
        let Some(judge) = self.browser_judge() else {
            return SiteActionReview::Ask {
                summary: None,
                reason: Some(BROWSER_REVIEW_FAILED.into()),
            };
        };
        let task_origin = crate::policy::owner_context::task_origin(self, &ctx.run);
        review_browser_action(judge, ctx, server, target, task_origin.as_ref(), self).await
    }

    async fn selected_tab_authorized(
        &self,
        run: &RunContext,
        server: &str,
        arguments: &serde_json::Map<String, Value>,
    ) -> bool {
        if self.use_isolated_browser(run) || !self.is_run_authorized(run).await {
            return false;
        }
        let key = mcp_tool_key(
            server,
            "browser_tabs",
            &Value::Object(arguments.clone()),
            None,
            None,
            false,
        )
        .denial_key();
        self.active_denial(run, &key).await.is_none()
    }

    async fn approve_live_action(
        &self,
        run: &RunContext,
        server: &str,
        tool: &str,
        arguments: &serde_json::Map<String, Value>,
        destinations: &[String],
    ) -> bool {
        let [page, label, context] = destinations else {
            return false;
        };
        let text = match (tool, arguments.get("text")) {
            ("browser_type", Some(Value::String(text))) => Some(text.as_str()),
            ("browser_click", None) => None,
            _ => return false,
        };
        if self.use_isolated_browser(run) || !self.is_run_authorized(run).await {
            return false;
        }
        // Synthetic tab IDs and snapshot refs change with every attempt.
        // Preserve explicit refusals for the same action across new handles.
        let key = mcp_tool_key(
            server,
            tool,
            &serde_json::json!([page, label, context, text]),
            None,
            None,
            false,
        )
        .denial_key();
        if self.active_denial(run, &key).await.is_some() {
            return false;
        }
        let task = self
            .browser_group_label(run)
            .unwrap_or_else(|| "当前对话".into());
        let decision = self
            .browser_once(run, |format| {
                live_action_card(format, &task, page, label, context, text)
            })
            .await;
        if let Some(ApprovalChoice::Deny(note)) = decision {
            self.record_denial(run, key, note.as_deref()).await;
            return false;
        }
        matches!(decision, Some(ApprovalChoice::Allow))
            && self.is_run_authorized(run).await
            && self.active_denial(run, &key).await.is_none()
    }

    async fn approve_network(
        &self,
        run: &RunContext,
        page: &str,
        method: &str,
        destinations: &[String],
        resource_type: Option<&str>,
        review_script: bool,
    ) -> bool {
        if destinations.is_empty() || !self.is_run_authorized(run).await {
            return false;
        }
        // A refusal follows each origin across retries, changed tab IDs and
        // differently batched script loads in this conversation.
        let mut denials = Vec::new();
        if method == "READ" && resource_type == Some("Script") {
            for origin in destinations {
                denials.push(
                    mcp_tool_key(
                        "cortana.local/network",
                        "browser_script",
                        &serde_json::json!([page, origin]),
                        None,
                        None,
                        false,
                    )
                    .denial_key(),
                );
            }
            if self.script_refused(run, &denials).await {
                return false;
            }
            if review_script {
                let approved = if self.bypass() {
                    true
                } else if let Some(judge) = self.browser_judge() {
                    review_browser_script(judge, self, run, page, destinations).await
                } else {
                    false
                };
                if !self.is_run_authorized(run).await || self.script_refused(run, &denials).await {
                    return false;
                }
                if approved {
                    let data = serde_json::json!({
                        "resource_type": "Script", "page": page, "origins": destinations,
                        "approval": if self.bypass() { "bypass" } else { "judge" },
                    });
                    if let Err(error) = run.tape.event("mcp_network", data).await {
                        tracing::warn!(%error, "Could not record a script approval");
                    }
                    return true;
                }
            }
        }
        let message = network_card(page, method, &destinations.join("\n"), resource_type);
        let body = |format: Format| {
            let message = format.excerpt(&message, 1600);
            if matches!(method, "EXISTING_READ" | "EXISTING_CONTROL") {
                let label = self
                    .browser_group_label(run)
                    .unwrap_or_else(|| "当前对话".into());
                let label = crate::policy::owner_context::browser_text(&label);
                format!("{message}\n请求任务 {}", format.excerpt(&label, 80))
            } else {
                tagged(run, true, format, message)
            }
        };
        let decision = self.browser_once(run, body).await;
        if let Some(ApprovalChoice::Deny(note)) = &decision {
            for key in denials {
                self.record_denial(run, key, note.as_deref()).await;
            }
            return false;
        }
        matches!(decision, Some(ApprovalChoice::Allow))
            && self.is_run_authorized(run).await
            && !self.script_refused(run, &denials).await
    }

    async fn approve(&self, run: &RunContext, request: &ApprovalRequest<'_>) -> Approval {
        let (initial_key, _) = approval_key(request);
        let denial_key = initial_key.denial_key();
        if let Some(reason) = authorization::active_denial(self, run, &denial_key).await {
            return Approval::Deny(Some(reason));
        }
        if self.bypass() {
            if !self.is_run_authorized(run).await {
                return Approval::Deny(Some("Authorization revoked.".into()));
            }
            return Approval::Bypass;
        }
        let (options, topic_scope) = approval_options(request);
        let context = self.prompt_context(run).await;
        let decision = match self.resolve_destination_with_channel(run).await {
            Some((channel, Destination::Html(surface))) => {
                let body = tagged(
                    run,
                    request.sites,
                    Format::Html,
                    card(Format::Html, request, topic_scope.as_ref()),
                );
                if !cortana_subagent::is_subagent(run)
                    && let Some(app) = self.app()
                {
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
                self.dedup_blocking(run, denial_key.clone(), || async {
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
                    .map_err(|error| error.to_string())
                })
                .await
            }
            Some((channel, Destination::Terminal(terminal))) => {
                let _wait = self.blocking_approval_guard(run);
                self.dedup_blocking(run, denial_key.clone(), || async {
                    terminal_approval(
                        terminal,
                        tagged(
                            run,
                            request.sites,
                            Format::Plain,
                            card(Format::Plain, request, topic_scope.as_ref()),
                        ),
                        TERMINAL_HINT,
                        options,
                    )
                    .await
                    .map_err(|error| error.to_string())
                    .inspect(|choice| self.record_topic_choice(run, &channel, choice, topic_scope))
                })
                .await
            }
            None => return Approval::Deny(Some(unavailable(run))),
        };
        if let Ok(ApprovalChoice::Deny(note)) = &decision {
            self.record_denial(run, denial_key, note.as_deref()).await;
        }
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

fn live_action_card(
    format: Format,
    task: &str,
    page: &str,
    label: &str,
    context: &str,
    text: Option<&str>,
) -> String {
    let clean = crate::policy::owner_context::browser_text;
    let mut body = Body::start(format, "原页操作确认");
    body.line(&format!("请求任务  {}", clean(task)), 280);
    body.line(&format!("来源  {page}"), 380);
    body.line(
        if text.is_some() {
            "仅允许本次输入。网页可能同步草稿或更改数据。点击发送仍需单独确认。"
        } else {
            "仅允许本次点击。可能立即发送消息或更改数据，请先核对对象和草稿。"
        },
        320,
    );
    body.line(
        "网页可通过 WebSocket 等连接通信。确认的是这次界面操作，无法逐条核验网页自己的通信。",
        360,
    );
    body.line("以下标题和控件名称来自网页，可能不准确。", 180);
    body.line(&format!("页面或聊天对象  {}", clean(context)), 640);
    body.line(&format!("控件  {}", clean(label)), 410);
    if let Some(value) = text {
        let preview = if value.is_empty() {
            "（清空输入框）".to_owned()
        } else if crate::policy::contains_secret(value)
            || ((4..=8).contains(&value.trim().len())
                && value.trim().bytes().all(|b| b.is_ascii_digit()))
        {
            "（已隐藏敏感内容）".to_owned()
        } else {
            clean(value)
        };
        body.line("拟输入内容预览", 64);
        body.code(&preview, 600);
    }
    body.text
}

fn network_card(
    page: &str,
    method: &str,
    destination: &str,
    resource_type: Option<&str>,
) -> String {
    match method {
        "EXISTING_READ" => format!(
            "已有标签页授权确认\n来源 {page}\n本次任务只读，不刷新。任务结束后保留原标签页。"
        ),
        "EXISTING_CONTROL" => format!(
            "已有标签页授权确认\n来源 {page}\n原页将重新加载，未保存内容可能丢失。允许点击与填写，发送写入仍需逐次确认。任务结束后保留原标签页。"
        ),
        "READ" => {
            let kind = match resource_type {
                Some("Script") => "第三方脚本（可读取当前页面数据）",
                Some("Stylesheet") => "样式表",
                Some("Image") => "图片",
                Some("Font") => "字体",
                Some("api") => "只读 API 和跨域预检",
                _ => "网页资源、脚本和只读 API",
            };
            format!(
                "共享网页跨域读取\n页面 {page}\n类型 {kind}\n来源 {destination}\n仅本页有效，写入仍需逐次确认。"
            )
        }
        _ => format!(
            "共享网页写入确认\n页面 {page}\n请求 {method} {destination}\n本次请求可能携带当前登录凭据并更改外部数据。已隐藏查询参数、请求头和正文。仅允许这一次。"
        ),
    }
}

fn tagged(run: &RunContext, sites: bool, format: Format, body: String) -> String {
    let prefix = if sites && cortana_subagent::is_subagent(run) {
        let mode = match cortana_subagent::subagent_browser_mode(run) {
            cortana_subagent::BrowserMode::Isolated => "独立隔离浏览器",
            cortana_subagent::BrowserMode::Shared => "共享已登录浏览器",
        };
        crate::subagents::title(run, &format!("({mode}) "))
    } else {
        crate::subagents::title(run, "")
    };
    format!("{}{body}", format.excerpt(&prefix, 220))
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

fn mcp_tool_key(
    server: &str,
    tool: &str,
    args: &Value,
    site: Option<&str>,
    page: Option<&str>,
    can_remember: bool,
) -> Key {
    let mut args = args.clone();
    // A new child gets a fresh context on every attempt. It cannot reset a
    // refusal by changing only the transport-generated identity.
    if tool == "browser_tabs"
        && args["action"] == "new"
        && let Some(obj) = args.as_object_mut()
    {
        if obj
            .get("isolatedContext")
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("cortana:subagent:"))
        {
            obj.remove("isolatedContext");
        }
        if obj.get("background") == Some(&Value::Bool(true)) {
            obj.remove("background");
        }
        // A selected-tab request takes an origin. Both accepted spellings
        // must hit the same refusal even if a later task adds the root slash.
        if obj.get("existing") == Some(&Value::Bool(true))
            && let Some(Value::String(url)) = obj.get_mut("url")
            && url.ends_with('/')
        {
            url.pop();
        }
    }
    Key::McpTool {
        server: server.to_owned(),
        tool: tool.to_owned(),
        site: site.map(str::to_owned),
        page: page.map(str::to_owned),
        args_hash: Sha256::digest(authorization::canonical_json(&args).as_bytes()).into(),
        can_remember,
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
        let key = mcp_tool_key(
            &server,
            &tool,
            target.arguments,
            target.site,
            target.page,
            request.can_remember,
        );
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
    let heading = match (request.can_remember, target.site) {
        (true, Some(_)) => "网站访问请求",
        (false, Some(_)) => "网站敏感操作确认",
        (_, None) => "浏览器操作确认",
    };
    let mut body = Body::start(format, heading);
    let context = target.page_context;
    let clean = crate::policy::owner_context::browser_text;
    let clean_url = crate::policy::owner_context::browser_url_text;
    if let Some(site) = target.site {
        body.line(&format!("网站：{}", clean_url(site)), 250);
    }
    if let Some(page) = target.page {
        let title = context
            .and_then(|c| c.page_title.as_deref())
            .map(|title| format!("{} · ", clip(&clean(title), 48)))
            .unwrap_or_default();
        body.line(&format!("当前页面：{title}{}", clean_url(page)), 500);
    } else if let Some(url) = target_url(target) {
        body.line(&format!("目标地址：{}", clean_url(url)), 500);
    }
    let summary = request.action_summary;
    let field = |field: Option<&str>| field.map(clean).filter(|s| !s.is_empty());
    let unknown = context.is_some_and(|ctx| ctx.unverified());
    if !is_pure_url_visit(target) || !request.can_remember {
        let (purpose, effect) = browser_action(target);
        let element = field(summary.and_then(|s| s.element.as_deref()))
            .filter(|_| !unknown)
            .unwrap_or_else(|| control_label(target));
        let purpose = field(summary.and_then(|s| s.purpose.as_deref())).unwrap_or(purpose);
        let consequence = field(summary.and_then(|s| s.consequence.as_deref())).unwrap_or(effect);
        body.line(&format!("操作目标：{}", clean(&element)), 420);
        body.line(&format!("操作目的：{}", clean(&purpose)), 280);
        body.line(&format!("预计后果：{}", clean(&consequence)), 460);
    }
    let reason = field(summary.and_then(|s| s.reason.as_deref())).or_else(|| field(request.reason));
    let fallback = match target.name {
        "browser_file_upload" | "browser_drop" => "向网页上传本地文件",
        _ if !request.can_remember => "规则要求每次询问",
        _ if target.site.is_some() => "此网站尚未放行",
        _ => "无法识别网站",
    };
    let mut reason = reason.unwrap_or_else(|| fallback.into());
    if unknown {
        let missing = crate::policy::owner_context::UNKNOWN_CONTROL;
        if !reason.contains(missing) {
            reason = format!("{missing}。{reason}");
        }
    }
    body.line(&format!("需确认原因：{reason}"), 490);
    let server = server_line(request);
    body.line(
        &format!("来源：{}", clean(server.trim_start_matches("服务器："))),
        320,
    );
    if request.can_remember
        && let Some(TopicScope::McpSite(scope)) = topic_scope
    {
        // The scope embeds a hostname in prose. Apply code filtering only to the prose.
        let description = scope.description();
        let line = match description.split_once(&scope.site) {
            Some((before, after)) => format!(
                "{} {} {}",
                clean(before),
                clean_url(&scope.site),
                clean(after)
            ),
            None => clean(&description),
        };
        body.line(&line, 440);
    }
    body.text
}

fn control_label(target: &Target<'_>) -> String {
    let describe = |node: &cortana_mcp::InspectedElement| {
        let role = match node.role.as_str() {
            "button" => "按钮",
            "checkbox" => "复选框",
            "textbox" | "searchbox" | "spinbutton" => "输入框",
            "combobox" | "listbox" => "选择框",
            "radio" => "单选框",
            "link" => "链接",
            "dialog" | "alertdialog" => "弹窗",
            "option" => "选项",
            _ => "控件",
        };
        let mut name = if node.name.is_empty() {
            role.into()
        } else {
            format!("「{}」{role}", node.name)
        };
        if let Some(container) = node.ancestors.iter().rev().find_map(|s| {
            s.strip_prefix("dialog ")
                .or_else(|| s.strip_prefix("form "))
        }) {
            name = format!("「{container}」中的{name}");
        }
        for state in &node.states {
            name.push_str(match state.as_str() {
                "checked" => "（已勾选）",
                "disabled" => "（已禁用）",
                "active" => "（当前焦点）",
                "expanded" => "（已展开）",
                _ => "",
            });
        }
        name
    };
    if let Some(ctx) = target.page_context {
        let controls: Vec<_> = ctx
            .elements
            .iter()
            .filter(|e| e.found)
            .map(describe)
            .collect();
        if !controls.is_empty() {
            return controls.join(if target.name == "browser_drag" {
                " → "
            } else {
                "、"
            });
        }
        if matches!(target.name, "browser_press_key" | "browser_handle_dialog")
            && let Some(active) = &ctx.active
        {
            return describe(active);
        }
        if !ctx.elements.is_empty() {
            return "未核实的页面控件".into();
        }
    }
    match target.name {
        "browser_evaluate" => "当前页面及其可访问的数据".into(),
        "browser_file_upload" | "browser_drop" => "本地文件和网页接收区域".into(),
        "browser_handle_dialog" => "当前弹窗".into(),
        "browser_fill_form" => format!(
            "表单中的 {} 个字段",
            target.arguments["fields"].as_array().map_or(0, Vec::len)
        ),
        "browser_drag" => "待拖动的控件和放置位置".into(),
        "browser_tabs" => "浏览器标签页".into(),
        _ => target.arguments["element"]
            .as_str()
            .map(|s| {
                format!(
                    "{}（助手描述，未经核实）",
                    crate::policy::owner_context::browser_text(s)
                )
            })
            .unwrap_or_else(|| "当前页面".into()),
    }
}

fn browser_action(target: &Target<'_>) -> (String, String) {
    let args = target.arguments;
    let (purpose, effect) = match target.name {
        "browser_click" => ("点击页面控件", "可能提交表单、修改网站数据或打开新页面"),
        "browser_type" if args["submit"] == true => ("填写并提交内容", "输入内容将提交给网站"),
        "browser_type" => ("填写输入框", "页面可读取所填内容，部分网站会自动保存"),
        "browser_fill_form" => ("填写表单", "多个字段将被改写，网站可能自动保存"),
        "browser_select_option" => ("更改选项", "可能立即改变设置或触发后续操作"),
        "browser_hover" => ("将指针移到控件上", "可能展开菜单或显示更多信息"),
        "browser_drag" => ("拖动并放置控件", "可能移动项目或改变排列顺序"),
        "browser_press_key" => match args["key"].as_str() {
            Some("Enter") => ("按下回车键", "可能提交表单或确认当前操作"),
            Some("Escape") => ("按下退出键", "可能关闭弹窗并丢弃未保存的内容"),
            _ => ("向当前焦点发送按键", "可能输入内容或触发快捷操作"),
        },
        "browser_handle_dialog" if args["accept"] == true => {
            ("确认弹窗", "可能立即执行弹窗中要求确认的操作")
        }
        "browser_handle_dialog" => ("取消弹窗", "将中止弹窗请求的操作"),
        "browser_file_upload" | "browser_drop" => {
            ("向网页上传本地文件", "网站将能读取这些文件的内容")
        }
        "browser_evaluate" => {
            let script = args["function"].as_str().unwrap_or_default().to_lowercase();
            let mut risks = Vec::new();
            for (terms, risk) in [
                (
                    &["cookie", "token", "storage", "password", "credential"][..],
                    "读取 Cookie 或登录凭据",
                ),
                (
                    &[
                        "fetch(",
                        "xmlhttprequest",
                        "websocket",
                        "sendbeacon",
                        "post",
                        "put",
                        "delete",
                        "patch",
                    ],
                    "发起网络请求或写入网站数据",
                ),
                (&["submit", ".value", ".click("], "修改或提交表单"),
                (
                    &["eval(", "atob(", "fromcharcode", "new function"],
                    "运行经过混淆的代码",
                ),
            ] {
                if terms.iter().any(|term| script.contains(term)) {
                    risks.push(risk);
                }
            }
            if risks.is_empty() {
                risks.push("读取页面数据或执行页面操作");
            }
            return (
                "在当前页面执行脚本".into(),
                format!("脚本可能{}", risks.join("、")),
            );
        }
        "browser_tabs" if args["action"] == "close" => ("关闭标签页", "未保存的页面内容可能丢失"),
        "browser_tabs" if args["action"] == "focus" => {
            ("前置显示标签页", "该标签页将被切到浏览器前台")
        }
        "browser_tabs" if args["action"] == "select" => ("切换标签页", "后续操作将作用于所选页面"),
        "browser_tabs" | "browser_navigate" | "browser_navigate_back" => {
            ("打开网页", "浏览器将访问目标页面")
        }
        "browser_snapshot" | "browser_take_screenshot" => {
            ("读取页面内容", "页面中显示的信息将提供给助手")
        }
        _ => ("执行浏览器操作", "无法确定全部影响，可能改变页面或网站数据"),
    };
    (purpose.into(), effect.into())
}

fn target_url<'a>(target: &Target<'a>) -> Option<&'a str> {
    if target.name == "browser_tabs"
        && matches!(
            target.arguments["action"].as_str(),
            Some("focus" | "close" | "list")
        )
    {
        return None;
    }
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
                matches!(key.as_str(), "url" | "action" | "tabId" | "background")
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
