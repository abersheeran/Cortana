pub(super) mod format;

use std::{
    fmt::Write,
    sync::{Arc, OnceLock, RwLock, Weak},
};

use async_trait::async_trait;
use cortana_channel_telegram::{Button, Prompt, Reply};
use cortana_claude_code::{Approval, Approver, OwnerWait, Permission, Question, SessionInfo};
use cortana_core::{BoxError, RunContext, ToolContext};
use cortana_live::{is_task, origin, task_id, thread};
use cortana_topic::{Topics, run_topic};
use serde_json::Value;

use self::format::Format;
use crate::{
    CLI_TAPE,
    app::App,
    channels::{Channel, origin_name},
    config::ClaudeCodeApproval,
    desktop::{DESKTOP_TAPE, Desktop},
    hub::{Hub, TURN_STATE_KEY},
    owner_scope::TapeTopic,
    policy::authorization,
    policy::{AutoJudge, ClaudeCodePolicy, ClaudeDecision, ClaudeRequest, DenialLedger, REVOKED},
    prompt_surface::{HtmlAsking, HtmlSurface, PromptContext, PromptSource},
    terminal::Terminal,
};

/// RAII guard tracking both task-progress UI state and owning-topic pending approval counts.
#[derive(Default)]
pub(super) struct BlockingApprovalWait {
    _task: Option<crate::task_progress::BlockingApprovalGuard>,
    _thread: Option<crate::approvals::BlockingThreadGuard>,
}

/// Owner approvals and notices are routed to the conversation that requested them.
#[derive(Default)]
pub(super) struct Owners {
    /// Local desktop conversation, when this is a desktop host.
    pub desktop: Option<Desktop>,
    /// Local terminal conversation, when this is a terminal chat.
    pub terminal: Option<Terminal>,
    /// Explicit global authorization bypass switch (`bypass = true` in `config.toml`).
    bypass: bool,
    telegram: RwLock<Option<Arc<dyn Channel>>>,
    topics: OnceLock<(Topics, Hub)>,
    app: OnceLock<Weak<App>>,
    pub(crate) peekaboo: OnceLock<Vec<String>>,
    browser_judge: OnceLock<AutoJudge>,
    lark_judge: OnceLock<AutoJudge>,
    claude_code: OnceLock<ClaudeCodePolicy>,
    codex: OnceLock<ClaudeCodePolicy>,
    dsh: OnceLock<ClaudeCodePolicy>,
    /// Fallback for Claude Code refusals that could not be written to the tape.
    pub(super) claude_denials: DenialLedger,
}

pub(super) enum Destination<'a> {
    Html(HtmlSurface<'a>),
    Terminal(&'a Terminal),
}

impl Owners {
    /// Create the local routes. A supervisor can mount Telegram after taking its lease.
    pub(super) fn new(desktop: Option<Desktop>, terminal: Option<Terminal>) -> Self {
        Self {
            desktop,
            terminal,
            ..Self::default()
        }
    }

    /// Configure the explicit global authorization bypass switch loaded from `config.toml`.
    pub(super) fn with_bypass(mut self, bypass: bool) -> Self {
        self.bypass = bypass;
        self
    }

    /// Whether explicit global authorization bypass (`bypass = true`) is active for this process.
    pub(super) fn bypass(&self) -> bool {
        self.bypass
    }

    /// Change the shared Telegram route used by approvals and the outbox.
    pub(super) fn set_telegram(&self, channel: Option<Arc<dyn Channel>>) {
        *self.telegram.write().unwrap() = channel;
    }

    /// Read the currently available Telegram route.
    pub(super) fn telegram(&self) -> Option<Arc<dyn Channel>> {
        self.telegram.read().unwrap().clone()
    }

    /// Install Claude Code screening before starting any sessions.
    pub(super) fn set_claude_code_policy(&self, policy: ClaudeCodePolicy) {
        let _ = self.claude_code.set(policy);
    }

    /// Install Codex screening independently of the Claude Code approval mode.
    pub(super) fn set_codex_policy(&self, policy: ClaudeCodePolicy) {
        let _ = self.codex.set(policy);
    }

    /// Configure permission screening independently for DeepSeek Harness.
    pub(super) fn set_dsh_policy(&self, policy: ClaudeCodePolicy) {
        let _ = self.dsh.set(policy);
    }

    /// Installs the judge used to review actions on sites the owner has allowed.
    pub(super) fn set_browser_judge(&self, judge: AutoJudge) {
        let _ = self.browser_judge.set(judge);
    }

    /// The configured browser action judge, if the application installed one.
    pub(super) fn browser_judge(&self) -> Option<&AutoJudge> {
        self.browser_judge.get()
    }

    /// Installs the intent judge for owner-requested Lark replies.
    pub(super) fn set_lark_judge(&self, judge: AutoJudge) {
        let _ = self.lark_judge.set(judge);
    }

    /// The configured Lark reply judge, if the application installed one.
    pub(super) fn lark_judge(&self) -> Option<&AutoJudge> {
        self.lark_judge.get()
    }

    pub(super) fn bind_app(&self, app: &Arc<App>) {
        let _ = self.topics.set((app.topics.clone(), app.hub.clone()));
        let _ = self.app.set(Arc::downgrade(app));
    }

    pub(super) fn app(&self) -> Option<Arc<App>> {
        self.app.get()?.upgrade()
    }

    pub(super) async fn active_denial(
        &self,
        run: &RunContext,
        key: &crate::approvals::DenialKey,
    ) -> Option<String> {
        authorization::active_denial(self, run, key).await
    }

    pub(super) async fn record_denial(
        &self,
        run: &RunContext,
        key: crate::approvals::DenialKey,
        note: Option<&str>,
    ) {
        authorization::record_denial(self, run, key, note).await;
    }

    pub(super) async fn dedup_blocking<F, Fut>(
        &self,
        run: &RunContext,
        key: crate::approvals::DenialKey,
        ask: F,
    ) -> Result<ApprovalChoice, String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<ApprovalChoice, String>>,
    {
        if let Some(app) = self.app() {
            app.approvals.dedup_blocking(thread(run), key, ask).await
        } else {
            ask().await
        }
    }

    pub(super) fn topic_services(&self) -> Option<&(Topics, Hub)> {
        self.topics.get()
    }

    pub(super) fn blocking_approval_guard(&self, run: &RunContext) -> BlockingApprovalWait {
        let Some(app) = self.app() else {
            return BlockingApprovalWait::default();
        };
        let task = task_id(run).map(|id| app.task_progress.enter_blocking_approval(id));
        let thread = Some(app.approvals.enter_blocking_thread(thread(run)));
        BlockingApprovalWait {
            _task: task,
            _thread: thread,
        }
    }

    pub(super) fn record_topic_choice(
        &self,
        run: &RunContext,
        channel: &str,
        choice: &ApprovalChoice,
        scope: Option<crate::approvals::TopicScope>,
    ) {
        if matches!(choice, ApprovalChoice::AllowTopic)
            && let (Some(app), Some(scope)) = (
                self.app(),
                scope.and_then(crate::approvals::TopicScope::at_approval),
            )
        {
            if app.hub.is_channel_revoked(channel) {
                return;
            }
            if channel.starts_with("telegram:")
                && let Some(telegram) = self.telegram()
                && !telegram.owns(channel)
            {
                return;
            }
            app.approvals.grant_topic_for_channel(run, channel, scope);
        }
    }

    /// Current physical origin channel for `run` (reflecting any foreground mid-turn switch).
    pub(super) fn active_origin(&self, run: &RunContext) -> String {
        self.app()
            .map_or_else(|| origin(run).to_owned(), |app| app.active_origin(run))
    }

    /// Resolve the current authorized physical channel for `run`, including task follow-ups.
    pub(super) async fn resolve_origin(&self, run: &RunContext) -> String {
        if let Some(app) = self.app() {
            app.owner_scope.warm(&app.topics).await;
            if is_task(run) {
                let target = app
                    .owner_scope
                    .resolve_task_destination(&app.topics, origin(run), thread(run))
                    .await
                    .unwrap_or_else(|_| {
                        crate::owner_scope::OwnerScope::fallback_task_destination(
                            origin(run),
                            thread(run),
                        )
                    });
                app.approvals.sync_task_conversation(run, &target);
                return target;
            }
        }
        self.active_origin(run)
    }

    /// Synchronously verify that `run` is still authorized under the live Telegram/owner policy.
    pub(super) fn is_run_authorized_sync(&self, run: &RunContext) -> bool {
        let target = self.active_origin(run);
        if target == crate::owner_scope::BLOCKED_OWNER_DESTINATION {
            return false;
        }
        if !target.starts_with("telegram:") {
            return true;
        }
        if let Some(telegram) = self.telegram()
            && !telegram.owns(&target)
        {
            return false;
        }
        let Some(app) = self.app() else {
            return true;
        };
        if !is_task(run)
            && let Some(conv) = app.conversations.get(thread(run))
            && !conv.is_surface_authorized()
        {
            return false;
        }
        if app.hub.is_channel_revoked(&target) {
            return false;
        }
        if crate::app::run_space(run) == crate::owner_scope::OWNER_SPACE
            && !crate::channels::chat_id(&target)
                .is_some_and(|uid| app.owner_scope.can_share_telegram_sync(uid))
        {
            return false;
        }
        true
    }

    /// Verify asynchronously that `run` is still authorized to execute tools and reach its owner.
    pub(super) async fn is_run_authorized(&self, run: &RunContext) -> bool {
        let target = self.resolve_origin(run).await;
        if target == crate::owner_scope::BLOCKED_OWNER_DESTINATION {
            return false;
        }
        if !target.starts_with("telegram:") {
            return true;
        }
        if let Some(telegram) = self.telegram()
            && !telegram.owns(&target)
        {
            return false;
        }
        let Some(app) = self.app() else {
            return true;
        };
        if !is_task(run)
            && let Some(conv) = app.conversations.get(thread(run))
            && !conv.is_surface_authorized()
        {
            return false;
        }
        if app.hub.is_channel_revoked(&target) {
            return false;
        }
        if crate::app::run_space(run) == crate::owner_scope::OWNER_SPACE {
            let Some(uid) = crate::channels::chat_id(&target) else {
                return false;
            };
            if !app
                .owner_scope
                .can_share_telegram(&app.topics, uid)
                .await
                .unwrap_or(false)
            {
                return false;
            }
        }
        !(is_task(run)
            && matches!(
                app.owner_scope
                    .resolve_tape_topic(&app.topics, &target, thread(run))
                    .await,
                Ok(TapeTopic::Forbidden) | Err(_)
            ))
    }

    pub(super) async fn prompt_context(&self, run: &RunContext) -> PromptContext {
        if !is_task(run)
            && let Some(app) = self.app()
            && let Some(context) = app.conversations.active_prompt_context(run)
        {
            return context;
        }
        let mut context = PromptContext {
            source: if is_task(run) {
                task_id(run).map(PromptSource::Task)
            } else {
                run.state
                    .get(TURN_STATE_KEY)
                    .and_then(Value::as_str)
                    .map(|turn| PromptSource::Turn(turn.to_owned()))
            },
            ..PromptContext::default()
        };
        if let Some(topic) = run_topic(run) {
            context.reply_to = topic.reply_to;
        } else if is_task(run)
            && let Some((topics, _)) = self.topics.get()
        {
            let target = self.resolve_origin(run).await;
            if target.starts_with("telegram:") {
                let resolved = if let Some(app) = self.app() {
                    app.owner_scope
                        .resolve_tape_topic(topics, &target, thread(run))
                        .await
                } else {
                    topics
                        .find_by_tape_readonly(&target, thread(run))
                        .await
                        .map(|opt| match opt {
                            Some(topic) => TapeTopic::Found {
                                space: target.clone(),
                                topic,
                            },
                            None => TapeTopic::NotFound,
                        })
                };
                match resolved {
                    Ok(TapeTopic::Found { space, topic }) => {
                        if let Some(task) = task_id(run) {
                            context.reply_to = topics
                                .lookup_task_trigger_in(&space, &target, task, topic.id)
                                .await
                                .unwrap_or_else(|error| {
                                    tracing::debug!(
                                        %error,
                                        "Could not resolve task prompt trigger"
                                    );
                                    None
                                });
                        }
                    }
                    Ok(TapeTopic::Forbidden | TapeTopic::NotFound) => (),
                    Err(error) => tracing::debug!(%error, "Could not resolve task prompt topic"),
                }
            }
        }
        context
    }

    /// Where to reach the owner of the run together with the resolved physical channel.
    pub(super) async fn resolve_destination_with_channel(
        &self,
        run: &RunContext,
    ) -> Option<(String, Destination<'_>)> {
        if !self.is_run_authorized(run).await {
            return None;
        }
        let target = self.resolve_origin(run).await;
        let destination = self.reach(&target)?;
        Some((target, destination))
    }

    /// Where to reach the owner of the run, resolving cross-channel task follow-ups.
    pub(super) async fn resolve_destination(&self, run: &RunContext) -> Option<Destination<'_>> {
        self.resolve_destination_with_channel(run)
            .await
            .map(|(_, destination)| destination)
    }

    pub(super) async fn blocking_prompt_auth<'a>(
        &'a self,
        run: Option<&'a RunContext>,
        surface: &HtmlSurface<'_>,
        thread_tape: Option<&str>,
    ) -> BlockingPromptAuth<'a> {
        let HtmlSurface::Telegram(client, chat_id) = surface else {
            return BlockingPromptAuth(None);
        };
        let prompt_channel = format!("telegram:{chat_id}");
        let policy_rx = self.app().map(|app| app.owner_scope.subscribe_policy());
        let disconnect_rx = self
            .app()
            .map(|app| app.hub.conversation(&prompt_channel).subscribe_disconnect());
        let allowlist_rx = client.subscribe_allowlist();
        let sending_rx = client.subscribe_sending();
        let mut owner_space =
            run.is_some_and(|run| crate::app::run_space(run) == crate::owner_scope::OWNER_SPACE);
        if !owner_space {
            if let Some(tape) = thread_tape {
                if tape == crate::owner_scope::OWNER_SPACE
                    || tape.starts_with(&format!("{}~", crate::owner_scope::OWNER_SPACE))
                {
                    owner_space = true;
                } else if let Some(app) = self.app() {
                    let resolved = app
                        .owner_scope
                        .resolve_tape_topic(&app.topics, &prompt_channel, tape)
                        .await;
                    owner_space = matches!(
                        resolved,
                        Ok(TapeTopic::Found { ref space, .. })
                            if space == crate::owner_scope::OWNER_SPACE
                    ) || matches!(resolved, Ok(TapeTopic::Forbidden));
                }
            } else if *chat_id > 0
                && let Some(app) = self.app()
            {
                owner_space = app.owner_scope.can_share_telegram_sync(*chat_id);
            }
        }
        BlockingPromptAuth(Some(TelegramPromptAuth {
            owners: self,
            run,
            prompt_channel,
            thread_tape: thread_tape.map(ToOwned::to_owned),
            owner_space,
            client: client.clone(),
            chat_id: *chat_id,
            policy_rx,
            disconnect_rx,
            allowlist_rx,
            sending_rx,
        }))
    }

    /// Where to reach the owner of the conversation on `tape`.
    pub(super) fn reach(&self, tape: &str) -> Option<Destination<'_>> {
        match tape {
            DESKTOP_TAPE => self
                .desktop
                .as_ref()
                .map(|desktop| Destination::Html(HtmlSurface::Desktop(desktop))),
            CLI_TAPE => self.terminal.as_ref().map(Destination::Terminal),
            _ => self.telegram()?.html_surface(tape).map(Destination::Html),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Agent {
    Claude,
    Codex,
    Dsh,
}

impl Agent {
    fn name(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Dsh => "DeepSeek Harness",
        }
    }

    fn policy(self, owners: &Owners) -> Option<&ClaudeCodePolicy> {
        match self {
            Self::Claude => owners.claude_code.get(),
            Self::Codex => owners.codex.get(),
            Self::Dsh => owners.dsh.get(),
        }
    }
}

#[async_trait]
impl Approver for Owners {
    async fn approve(
        &self,
        ctx: &ToolContext,
        session: &SessionInfo,
        request: &Permission,
        wait: &mut OwnerWait,
    ) -> Approval {
        self.approve_action(Agent::Claude, ctx, session, request, || wait.enter())
            .await
    }

    async fn answer(
        &self,
        ctx: &ToolContext,
        session: &SessionInfo,
        question: &Question,
        wait: &mut OwnerWait,
    ) -> Option<String> {
        self.answer_question(Agent::Claude, ctx, session, question, false, || {
            wait.enter()
        })
        .await
    }
}

fn codex_session(session: &cortana_codex::SessionInfo) -> SessionInfo {
    SessionInfo {
        id: session.id.clone(),
        title: session.title.clone(),
        cwd: session.cwd.clone(),
    }
}

#[async_trait]
impl cortana_codex::Approver for Owners {
    async fn approve(
        &self,
        ctx: &ToolContext,
        session: &cortana_codex::SessionInfo,
        request: &cortana_codex::Permission,
        wait: &mut cortana_codex::OwnerWait,
    ) -> cortana_codex::Approval {
        let permission = Permission {
            tool: request.tool.clone(),
            input: request.input.clone(),
            description: request.reason.clone(),
            blocked_path: request
                .blocked_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            can_always: false,
        };
        match self
            .approve_action(
                if ctx.call.name == "dsh" {
                    Agent::Dsh
                } else {
                    Agent::Codex
                },
                ctx,
                &codex_session(session),
                &permission,
                || wait.enter(),
            )
            .await
        {
            Approval::Allow | Approval::AllowAlways => cortana_codex::Approval::Allow,
            Approval::Deny(note) => cortana_codex::Approval::Deny {
                message: note.unwrap_or_else(|| "主人拒绝了该操作。".into()),
            },
        }
    }

    async fn answer(
        &self,
        ctx: &ToolContext,
        session: &cortana_codex::SessionInfo,
        question: &cortana_codex::Question,
        wait: &mut cortana_codex::OwnerWait,
    ) -> Option<String> {
        let is_secret = question.is_secret;
        let question = Question {
            header: question.header.clone(),
            question: question.question.clone(),
            options: question
                .options
                .iter()
                .map(|opt| cortana_claude_code::Choice {
                    label: opt.label.clone(),
                    description: opt.description.clone(),
                })
                .collect(),
            multi_select: question.multi_select,
        };
        self.answer_question(
            Agent::Codex,
            ctx,
            &codex_session(session),
            &question,
            is_secret,
            || wait.enter(),
        )
        .await
    }
}

impl Owners {
    async fn approve_action(
        &self,
        agent: Agent,
        ctx: &ToolContext,
        session: &SessionInfo,
        request: &Permission,
        enter: impl FnOnce() + Send,
    ) -> Approval {
        let run = &ctx.run;
        if !self.is_run_authorized(run).await {
            return Approval::Deny(Some(REVOKED.into()));
        }
        let policy = agent.policy(self);
        let action = policy.map(|policy| ClaudeRequest::new(policy, session, request));
        if agent != Agent::Claude
            && let Some(action) = &action
            && action.is_unverifiable()
            && let Some(reason) = action.hard
        {
            return Approval::Deny(Some(reason.into()));
        }
        let denial_key = action.as_ref().map(ClaudeRequest::denial_key);
        if let Some(key) = &denial_key
            && let Some(reason) = self.active_denial(run, key).await
        {
            return Approval::Deny(Some(reason));
        }
        if self.bypass() {
            if let Some(action) = &action {
                if let Some(reason) = action.active_owner_denial(self, ctx).await {
                    return Approval::Deny(Some(reason.into()));
                }
                if agent != Agent::Claude
                    && let ClaudeDecision::Deny(reason) = action.targets_unchanged()
                {
                    return Approval::Deny(Some(reason));
                }
            }
            if !self.is_run_authorized(run).await {
                return Approval::Deny(Some(REVOKED.into()));
            }
            let _ = run
                .tape
                .event(
                    "code_agent_approval",
                    serde_json::json!({
                        "agent": match agent {
                            Agent::Claude => "claude_code",
                            Agent::Codex => "codex",
                            Agent::Dsh => "dsh",
                        },
                        "session_id": session.id,
                        "tool": request.tool,
                        "basis": authorization::BYPASS_BASIS,
                    }),
                )
                .await;
            return Approval::Allow;
        }
        let mut screened_reason = None;
        if let Some(action) = &action
            && policy.is_some_and(|p| p.approval == ClaudeCodeApproval::Auto)
        {
            match action.screen(self, ctx).await {
                ClaudeDecision::Revoked => return Approval::Deny(Some(REVOKED.into())),
                ClaudeDecision::Allow => return Approval::Allow,
                ClaudeDecision::Deny(reason) => return Approval::Deny(Some(reason)),
                ClaudeDecision::AskOwner(reason) => screened_reason = Some(reason),
            }
        }
        if let Some(action) = &action
            && agent != Agent::Dsh
            && policy.is_some_and(|p| p.approval == ClaudeCodeApproval::Ask)
            && action.is_deterministically_authorized(self, ctx).await
        {
            return Approval::Allow;
        }
        let hard = action.as_ref().and_then(|action| action.hard);
        let reason = hard
            .or(screened_reason.as_deref())
            .or_else(|| policy.map(|_| "当前设置为每次询问"));
        let Some(destination) = self.resolve_destination(run).await else {
            return Approval::Deny(Some(unavailable(run)));
        };
        enter();
        let _wait = self.blocking_approval_guard(run);
        let options = if hard.is_some() || screened_reason.is_some() || !request.can_always {
            ApprovalOptions::Once
        } else {
            ApprovalOptions::Always
        };
        let context = self.prompt_context(run).await;
        let prompt = || async {
            match destination {
                Destination::Html(surface) => {
                    let body =
                        format::permission(agent, Format::Html, session, request, &context, reason);
                    html_approval(
                        self,
                        run,
                        surface,
                        &body,
                        match agent {
                            Agent::Claude => "回复这条消息：拒绝，并告诉 Claude Code 应该怎么做。",
                            Agent::Codex => "拒绝后请告诉 Codex 接下来怎么做。",
                            Agent::Dsh => "回复文字可拒绝 DeepSeek Harness 的请求并说明原因。",
                        },
                        options,
                        &context,
                    )
                    .await
                    .map_err(|error| error.to_string())
                }
                Destination::Terminal(terminal) => {
                    let body = format::permission(
                        agent,
                        Format::Plain,
                        session,
                        request,
                        &context,
                        reason,
                    );
                    terminal_approval(
                        terminal,
                        body,
                        match agent {
                            Agent::Claude => "输入选项编号；或者输入文字，表示拒绝并告诉 Claude Code 应该怎么做。",
                            Agent::Codex => "输入选项编号；或者输入文字，表示拒绝并告诉 Codex 应该怎么做。",
                            Agent::Dsh => "输入选项编号，或输入文字拒绝 DeepSeek Harness 的请求。",
                        },
                        options,
                    )
                    .await
                    .map_err(|error| error.to_string())
                }
            }
        };
        // An allow for a concurrent call in another agent or working directory
        // must never stand in for this Codex invocation. Refusals stay shared.
        let decision = if agent == Agent::Claude
            && let Some(key) = denial_key.clone()
        {
            self.dedup_blocking(run, key, prompt).await
        } else {
            prompt().await
        };
        if agent != Agent::Claude {
            if !self.is_run_authorized(run).await {
                return Approval::Deny(Some(REVOKED.into()));
            }
            if matches!(
                decision,
                Ok(ApprovalChoice::Allow | ApprovalChoice::AllowAlways)
            ) && let Some(action) = &action
                && let ClaudeDecision::Deny(reason) = action.targets_unchanged()
            {
                return Approval::Deny(Some(reason));
            }
        }
        match decision {
            Ok(ApprovalChoice::Allow | ApprovalChoice::AllowSite(_)) => Approval::Allow,
            Ok(ApprovalChoice::AllowAlways) => Approval::AllowAlways,
            Ok(ApprovalChoice::AllowTopic) => Approval::Deny(None),
            Ok(ApprovalChoice::Deny(note)) => {
                if let Some(action) = action.as_ref() {
                    action.owner_denied(self, ctx, note.as_deref()).await;
                } else if let Some(key) = denial_key {
                    self.record_denial(run, key, note.as_deref()).await;
                }
                Approval::Deny(note)
            }
            Err(error) => Approval::Deny(Some(format!(
                "Could not ask the owner for permission ({error})."
            ))),
        }
    }

    async fn answer_question(
        &self,
        agent: Agent,
        ctx: &ToolContext,
        session: &SessionInfo,
        question: &Question,
        is_secret: bool,
        enter: impl FnOnce() + Send,
    ) -> Option<String> {
        let run = &ctx.run;
        if !self.is_run_authorized(run).await {
            return None;
        }
        if !is_secret
            && let Some(policy) = agent.policy(self)
            && policy.approval == ClaudeCodeApproval::Auto
        {
            let answer = policy.answer(self, ctx, session, question).await;
            if !self.is_run_authorized(run).await {
                return None;
            }
            if answer.is_some() {
                return answer;
            }
        }
        let Some(destination) = self.resolve_destination(run).await else {
            tracing::warn!(
                channel = origin_name(origin(run)),
                "No destination for {} question",
                agent.name()
            );
            return None;
        };
        enter();
        let _wait = self.blocking_approval_guard(run);
        let context = self.prompt_context(run).await;
        let answer = match destination {
            Destination::Html(surface) => {
                html_question(
                    (agent, is_secret),
                    self,
                    run,
                    surface,
                    session,
                    question,
                    &context,
                )
                .await
            }
            Destination::Terminal(terminal) => {
                let mut body = format::question(agent, Format::Plain, session, question, &context);
                let _ = write!(body, "\n{}. 跳过", question.options.len() + 1);
                body.push_str(if question.multi_select {
                    "\n输入选项编号，多个用逗号分隔；或者输入文字作为自定义答案。"
                } else {
                    "\n输入选项编号；或者输入文字作为自定义答案。"
                });
                terminal
                    .ask(&body)
                    .await
                    .map(|line| terminal_answer(question, line))
            }
        };
        match answer {
            Ok(_) if agent != Agent::Claude && !self.is_run_authorized(run).await => None,
            Ok(answer) => answer,
            Err(_) => {
                tracing::warn!(
                    channel = origin_name(origin(run)),
                    "Could not deliver {} question",
                    agent.name()
                );
                None
            }
        }
    }
}

pub(super) fn unavailable(run: &RunContext) -> String {
    format!(
        "No owner prompt channel is available for {}.",
        origin_name(origin(run))
    )
}

pub(super) fn button(label: impl Into<String>, data: impl Into<String>) -> Button {
    Button {
        label: label.into(),
        data: data.into(),
    }
}

/// Approval choices shared by owner prompts.
pub(super) enum ApprovalOptions {
    #[cfg(target_os = "macos")]
    Application,
    Once,
    Topic,
    Always,
    Site(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ApprovalChoice {
    Allow,
    AllowTopic,
    AllowAlways,
    AllowSite(String),
    Deny(Option<String>),
}

impl ApprovalOptions {
    pub(super) fn buttons(&self) -> Vec<Vec<Button>> {
        let allow = button("允许", "allow");
        let deny = button("拒绝", "deny");
        match self {
            #[cfg(target_os = "macos")]
            Self::Application => vec![vec![allow, button("本话题允许此应用", "session"), deny]],
            Self::Once => vec![vec![allow, deny]],
            Self::Topic => vec![vec![allow, button("暂时允许", "session"), deny]],
            Self::Always => vec![vec![allow, button("始终允许", "always"), deny]],
            Self::Site(_) => vec![
                vec![button("允许", "session"), button("始终允许此网站", "site")],
                vec![deny],
            ],
        }
    }

    pub(super) fn reply(&self, reply: Reply) -> Option<ApprovalChoice> {
        match reply {
            Reply::Button(data) => match data.as_str() {
                "allow" | "session" | "topic" if matches!(self, Self::Site(_)) => {
                    Some(ApprovalChoice::AllowTopic)
                }
                "allow" => Some(ApprovalChoice::Allow),
                #[cfg(target_os = "macos")]
                "session" if matches!(self, Self::Application) => Some(ApprovalChoice::AllowTopic),
                "session" | "topic" if matches!(self, Self::Topic) => {
                    Some(ApprovalChoice::AllowTopic)
                }
                "always" if matches!(self, Self::Always) => Some(ApprovalChoice::AllowAlways),
                "site" => match self {
                    Self::Site(site) => Some(ApprovalChoice::AllowSite(site.clone())),
                    _ => None,
                },
                "deny" => Some(ApprovalChoice::Deny(None)),
                _ => None,
            },
            Reply::Text(text) if text.trim().is_empty() => Some(ApprovalChoice::Deny(None)),
            Reply::Text(text) => Some(ApprovalChoice::Deny(Some(text))),
        }
    }

    pub(super) fn terminal_prompt(&self, mut body: String, hint: &str) -> String {
        for (index, button) in self.buttons().iter().flatten().enumerate() {
            let _ = write!(body, "\n{}. {}", index + 1, button.label);
        }
        body.push('\n');
        body.push_str(hint);
        body
    }

    /// The decision for a terminal line: a choice number, or text that denies with a reason.
    pub(super) fn terminal_reply(&self, line: String) -> ApprovalChoice {
        let buttons = self.buttons().into_iter().flatten().collect::<Vec<_>>();
        let reply = match choice_index(&line, buttons.len()) {
            Some(index) => Reply::Button(buttons[index].data.clone()),
            None => Reply::Text(line),
        };
        self.reply(reply).expect("valid terminal reply")
    }
}

impl ApprovalChoice {
    pub(super) fn outcome(&self) -> String {
        match self {
            Self::Allow => "已允许".to_owned(),
            Self::AllowTopic => "已暂时允许".to_owned(),
            Self::AllowAlways => "已始终允许".to_owned(),
            Self::AllowSite(site) => format!("已始终允许此网站：{site}"),
            Self::Deny(None) => "已拒绝".to_owned(),
            Self::Deny(Some(reason)) => format!("已拒绝：{reason}"),
        }
    }
}

/// Live authorization guard for a blocking Telegram HTML prompt.
///
/// Tracks the exact `(prompt_channel, thread_tape, owner_space)` where the prompt was opened so
/// policy demotion, revocation, or disconnect immediately retracts the Telegram card even when a
/// Desktop follow-up later shifted `last_owner_channel` to `"desktop"`.
pub(super) struct BlockingPromptAuth<'a>(Option<TelegramPromptAuth<'a>>);

struct TelegramPromptAuth<'a> {
    owners: &'a Owners,
    run: Option<&'a RunContext>,
    prompt_channel: String,
    thread_tape: Option<String>,
    owner_space: bool,
    client: cortana_channel_telegram::Client,
    chat_id: i64,
    policy_rx: Option<tokio::sync::watch::Receiver<u64>>,
    disconnect_rx: Option<tokio::sync::watch::Receiver<u64>>,
    allowlist_rx: tokio::sync::watch::Receiver<u64>,
    sending_rx: tokio::sync::watch::Receiver<bool>,
}

const PROMPT_UNAUTHORIZED: &str = "Telegram prompt is no longer authorized for this conversation.";

async fn wait_watch<T>(
    rx: &mut Option<tokio::sync::watch::Receiver<T>>,
) -> Result<(), tokio::sync::watch::error::RecvError> {
    match rx {
        Some(rx) => rx.changed().await,
        None => std::future::pending().await,
    }
}

impl TelegramPromptAuth<'_> {
    async fn is_authorized(&self) -> bool {
        if !self.client.is_sending() {
            return false;
        }
        if !self.client.allows_chat(self.chat_id) {
            return false;
        }
        if let Some(telegram) = self.owners.telegram()
            && !telegram.owns(&self.prompt_channel)
        {
            return false;
        }
        if let Some(app) = self.owners.app() {
            if app.hub.is_channel_revoked(&self.prompt_channel) {
                return false;
            }
            if self.owner_space
                && (self.chat_id <= 0
                    || !app.owner_scope.can_share_telegram_sync(self.chat_id)
                    || !app
                        .owner_scope
                        .can_share_telegram(&app.topics, self.chat_id)
                        .await
                        .unwrap_or(false))
            {
                return false;
            }
            if let Some(thread_tape) = self.thread_tape.as_deref()
                && matches!(
                    app.owner_scope
                        .resolve_tape_topic(&app.topics, &self.prompt_channel, thread_tape)
                        .await,
                    Ok(TapeTopic::Forbidden) | Err(_)
                )
            {
                return false;
            }
        }
        if let Some(run) = self.run
            && !self.owners.is_run_authorized(run).await
        {
            return false;
        }
        true
    }

    async fn wait_invalidated(&mut self) {
        loop {
            if !self.is_authorized().await {
                return;
            }
            tokio::select! {
                res = wait_watch(&mut self.policy_rx) => {
                    if res.is_err() {
                        return;
                    }
                }
                res = wait_watch(&mut self.disconnect_rx) => {
                    if res.is_err() {
                        return;
                    }
                }
                res = self.allowlist_rx.changed() => {
                    if res.is_err() {
                        return;
                    }
                }
                res = self.sending_rx.changed() => {
                    if res.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

impl BlockingPromptAuth<'_> {
    pub(super) async fn verify(&self) -> Result<(), BoxError> {
        let Some(auth) = &self.0 else {
            return Ok(());
        };
        if auth.is_authorized().await {
            Ok(())
        } else {
            Err(PROMPT_UNAUTHORIZED.into())
        }
    }

    pub(super) async fn ask(
        &mut self,
        surface: HtmlSurface<'_>,
        prompt: &Prompt,
        hint: &str,
        context: &PromptContext,
    ) -> Result<HtmlAsking, BoxError> {
        let Some(auth) = &mut self.0 else {
            return surface.ask(prompt, hint, context).await;
        };
        if !auth.is_authorized().await {
            return Err(PROMPT_UNAUTHORIZED.into());
        }
        let asking = tokio::select! {
            biased;
            () = auth.wait_invalidated() => return Err(PROMPT_UNAUTHORIZED.into()),
            asking = surface.ask(prompt, hint, context) => asking?,
        };
        if !auth.is_authorized().await {
            drop(asking);
            return Err(PROMPT_UNAUTHORIZED.into());
        }
        Ok(asking)
    }

    pub(super) async fn next_reply(&mut self, asking: &mut HtmlAsking) -> Result<Reply, BoxError> {
        let Some(auth) = &mut self.0 else {
            return asking.reply().await;
        };
        tokio::select! {
            biased;
            () = auth.wait_invalidated() => Err(PROMPT_UNAUTHORIZED.into()),
            reply = asking.reply() => reply,
        }
    }

    pub(super) async fn edit(
        &mut self,
        asking: &mut HtmlAsking,
        prompt: &Prompt,
        hint: &str,
    ) -> Result<(), BoxError> {
        let Some(auth) = &mut self.0 else {
            return asking.edit(prompt, hint).await;
        };
        if !auth.is_authorized().await {
            return Err(PROMPT_UNAUTHORIZED.into());
        }
        tokio::select! {
            biased;
            () = auth.wait_invalidated() => return Err(PROMPT_UNAUTHORIZED.into()),
            result = asking.edit(prompt, hint) => result?,
        }
        if !auth.is_authorized().await {
            return Err(PROMPT_UNAUTHORIZED.into());
        }
        Ok(())
    }

    pub(super) async fn close(
        &mut self,
        asking: HtmlAsking,
        original: &str,
        outcome: &str,
    ) -> Result<(), BoxError> {
        let Some(auth) = &mut self.0 else {
            close(asking, original, outcome).await;
            return Ok(());
        };
        if !auth.is_authorized().await {
            drop(asking);
            return Err(PROMPT_UNAUTHORIZED.into());
        }
        tokio::select! {
            biased;
            () = auth.wait_invalidated() => return Err(PROMPT_UNAUTHORIZED.into()),
            () = close(asking, original, outcome) => {}
        }
        if !auth.is_authorized().await {
            return Err(PROMPT_UNAUTHORIZED.into());
        }
        Ok(())
    }
}

/// Asks for a decision on an HTML surface until the owner answers.
///
/// `body` is Telegram HTML and `hint` plain text shown under it. A text reply denies with
/// that text as the reason.
pub(super) async fn html_approval(
    owners: &Owners,
    run: &RunContext,
    surface: HtmlSurface<'_>,
    body: &str,
    hint: &str,
    options: ApprovalOptions,
    context: &PromptContext,
) -> Result<ApprovalChoice, BoxError> {
    html_approval_with(owners, run, surface, body, hint, options, context, |_| {}).await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn html_approval_with(
    owners: &Owners,
    run: &RunContext,
    surface: HtmlSurface<'_>,
    body: &str,
    hint: &str,
    options: ApprovalOptions,
    context: &PromptContext,
    on_choice: impl FnOnce(&ApprovalChoice),
) -> Result<ApprovalChoice, BoxError> {
    let mut auth = owners
        .blocking_prompt_auth(Some(run), &surface, Some(thread(run)))
        .await;
    let prompt = Prompt {
        html: body.into(),
        buttons: options.buttons(),
    };
    let mut asking = auth.ask(surface, &prompt, hint, context).await?;
    let approval = loop {
        if let Some(approval) = options.reply(auth.next_reply(&mut asking).await?) {
            break approval;
        }
    };
    if let Err(error) = auth.verify().await {
        drop(asking);
        return Err(error);
    }
    auth.close(asking, body, &approval.outcome()).await?;
    on_choice(&approval);
    Ok(approval)
}

/// Asks for a decision in the terminal with numbered approval choices.
///
/// `body` is plain text and `hint` follows the choices.
pub(super) async fn terminal_approval(
    terminal: &Terminal,
    body: String,
    hint: &str,
    options: ApprovalOptions,
) -> Result<ApprovalChoice, BoxError> {
    let line = terminal.ask(&options.terminal_prompt(body, hint)).await?;
    Ok(options.terminal_reply(line))
}

fn question_buttons(question: &Question, selected: &[bool]) -> Vec<Vec<Button>> {
    let mut rows = question
        .options
        .iter()
        .zip(selected)
        .enumerate()
        .map(|(index, (choice, checked))| {
            let label = Format::Plain
                .excerpt(&choice.label, 90)
                .replace(['\n', '\t'], " ");
            let label = if question.multi_select {
                let box_label = if *checked { "☑" } else { "☐" };
                format!("{box_label} {label}")
            } else {
                label
            };
            vec![button(label, format!("option-{index}"))]
        })
        .collect::<Vec<_>>();
    if question.multi_select {
        rows.push(vec![button("提交", "submit"), button("跳过", "skip")]);
    } else {
        rows.push(vec![button("跳过", "skip")]);
    }
    rows
}

async fn html_question(
    (agent, is_secret): (Agent, bool),
    owners: &Owners,
    run: &RunContext,
    surface: HtmlSurface<'_>,
    session: &SessionInfo,
    question: &Question,
    context: &PromptContext,
) -> Result<Option<String>, BoxError> {
    let mut auth = owners
        .blocking_prompt_auth(Some(run), &surface, Some(thread(run)))
        .await;
    let body = format::question(agent, Format::Html, session, question, context);
    let hint = if question.multi_select {
        "可以多选，选好后点「提交」。回复这条消息可以输入自定义答案。"
    } else {
        "回复这条消息可以输入自定义答案。"
    };
    let mut selected = vec![false; question.options.len()];
    let mut prompt = Prompt {
        html: body.clone(),
        buttons: question_buttons(question, &selected),
    };
    let mut asking = auth.ask(surface, &prompt, hint, context).await?;
    let answer = loop {
        match auth.next_reply(&mut asking).await? {
            Reply::Text(text) => break Some(text),
            Reply::Button(data) if data == "skip" => break None,
            Reply::Button(data) if data == "submit" && question.multi_select => {
                if selected.contains(&true) {
                    break Some(selected_labels(question, &selected));
                }
            }
            Reply::Button(data) => {
                let index = data
                    .strip_prefix("option-")
                    .and_then(|index| index.parse::<usize>().ok());
                let Some(index) = index.filter(|&index| index < selected.len()) else {
                    continue;
                };
                if !question.multi_select {
                    break Some(question.options[index].label.clone());
                }
                if let Err(error) = auth.verify().await {
                    drop(asking);
                    return Err(error);
                }
                selected[index] = !selected[index];
                prompt.buttons = question_buttons(question, &selected);
                auth.edit(&mut asking, &prompt, hint).await?;
            }
        }
    };
    if let Err(error) = auth.verify().await {
        drop(asking);
        return Err(error);
    }
    let outcome = answer.as_ref().map_or_else(
        || "已跳过".to_owned(),
        |text| {
            if is_secret {
                "已回答".to_owned()
            } else {
                format!("回答：{text}")
            }
        },
    );
    auth.close(asking, &body, &outcome).await?;
    Ok(answer)
}

/// Replaces the prompt with `original` and the bold `outcome`, removing its buttons.
pub(super) async fn close(asking: HtmlAsking, original: &str, outcome: &str) {
    let final_html = format!(
        "{original}\n\n<b>{}</b>",
        Format::Html.excerpt(outcome, 450)
    );
    let channel = asking.channel();
    if asking.close(&final_html).await.is_err() {
        tracing::warn!(channel, "Could not close the owner prompt");
    }
}

fn choice_index(line: &str, count: usize) -> Option<usize> {
    line.trim()
        .parse::<usize>()
        .ok()?
        .checked_sub(1)
        .filter(|&index| index < count)
}

fn terminal_answer(question: &Question, line: String) -> Option<String> {
    let count = question.options.len();
    let choice = choice_index(&line, count + 1);
    if choice == Some(count) {
        return None;
    }
    if !question.multi_select {
        return Some(choice.map_or(line, |index| question.options[index].label.clone()));
    }
    let mut selected = vec![false; count];
    for item in line.split(',') {
        let Some(index) = choice_index(item, count) else {
            return Some(line);
        };
        selected[index] = true;
    }
    Some(selected_labels(question, &selected))
}

fn selected_labels(question: &Question, selected: &[bool]) -> String {
    question
        .options
        .iter()
        .zip(selected)
        .filter(|(_, checked)| **checked)
        .map(|(option, _)| option.label.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
#[path = "claude_prompts/tests.rs"]
mod tests;
