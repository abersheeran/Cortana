pub(super) mod format;

use std::{
    fmt::Write,
    sync::{Arc, OnceLock, RwLock, Weak},
};

use async_trait::async_trait;
use cortana_channel_telegram::{Button, Prompt, Reply};
use cortana_claude_code::{Approval, Approver, Permission, Question, SessionInfo};
use cortana_core::{BoxError, RunContext};
use cortana_live::{is_task, origin, task_id, thread};
use cortana_topic::{Topics, run_topic};
use serde_json::Value;

use self::format::Format;
use crate::{
    CLI_TAPE,
    app::App,
    channels::{Channel, origin_name},
    desktop::{DESKTOP_TAPE, Desktop},
    hub::{Hub, TURN_STATE_KEY},
    prompt_surface::{HtmlAsking, HtmlSurface, PromptContext, PromptSource},
    terminal::Terminal,
};

/// Owner approvals and notices are routed to the conversation that requested them.
#[derive(Default)]
pub(super) struct Owners {
    /// Local desktop conversation, when this is a desktop host.
    pub desktop: Option<Desktop>,
    /// Local terminal conversation, when this is a terminal chat.
    pub terminal: Option<Terminal>,
    telegram: RwLock<Option<Arc<dyn Channel>>>,
    topics: OnceLock<(Topics, Hub)>,
    app: OnceLock<Weak<App>>,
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

    /// Change the shared Telegram route used by approvals and the outbox.
    pub(super) fn set_telegram(&self, channel: Option<Arc<dyn Channel>>) {
        *self.telegram.write().unwrap() = channel;
    }

    /// Read the currently available Telegram route.
    pub(super) fn telegram(&self) -> Option<Arc<dyn Channel>> {
        self.telegram.read().unwrap().clone()
    }

    pub(super) fn bind_app(&self, app: &Arc<App>) {
        let _ = self.topics.set((app.topics.clone(), app.hub.clone()));
        let _ = self.app.set(Arc::downgrade(app));
    }

    pub(super) fn app(&self) -> Option<Arc<App>> {
        self.app.get()?.upgrade()
    }

    pub(super) fn topic_services(&self) -> Option<&(Topics, Hub)> {
        self.topics.get()
    }

    pub(super) fn blocking_approval_guard(
        &self,
        run: &RunContext,
    ) -> Option<crate::task_progress::BlockingApprovalGuard> {
        let id = task_id(run)?;
        let app = self.app()?;
        Some(app.task_progress.enter_blocking_approval(id))
    }

    pub(super) fn record_topic_choice(
        &self,
        run: &RunContext,
        choice: &ApprovalChoice,
        scope: Option<crate::approvals::TopicScope>,
    ) {
        if matches!(choice, ApprovalChoice::AllowTopic)
            && let (Some(app), Some(scope)) = (
                self.app(),
                scope.and_then(crate::approvals::TopicScope::at_approval),
            )
        {
            app.approvals.grant_topic(run, scope);
        }
    }

    pub(super) async fn prompt_context(&self, run: &RunContext) -> PromptContext {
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
            match topics.find_by_tape(origin(run), thread(run)).await {
                Ok(Some(topic)) => {
                    if let Some(task) = task_id(run) {
                        context.reply_to = topics
                            .lookup_task_trigger(origin(run), task, topic.id)
                            .await
                            .unwrap_or_else(|error| {
                                tracing::debug!(%error, "Could not resolve task prompt trigger");
                                None
                            });
                    }
                }
                Ok(None) => (),
                Err(error) => tracing::debug!(%error, "Could not resolve task prompt topic"),
            }
        }
        context
    }

    /// Where to reach the owner of the run's origin conversation.
    pub(super) fn destination(&self, run: &RunContext) -> Option<Destination<'_>> {
        self.reach(origin(run))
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

#[async_trait]
impl Approver for Owners {
    async fn approve(
        &self,
        run: &RunContext,
        session: &SessionInfo,
        request: &Permission,
    ) -> Approval {
        let options = if request.can_always {
            ApprovalOptions::Always
        } else {
            ApprovalOptions::Once
        };
        let context = self.prompt_context(run).await;
        let _wait = self.blocking_approval_guard(run);
        let decision = match self.destination(run) {
            Some(Destination::Html(surface)) => {
                let body = format::permission(Format::Html, session, request, &context);
                html_approval(
                    surface,
                    &body,
                    "回复这条消息：拒绝，并告诉 Claude Code 应该怎么做。",
                    options,
                    &context,
                )
                .await
            }
            Some(Destination::Terminal(terminal)) => {
                let body = format::permission(Format::Plain, session, request, &context);
                terminal_approval(
                    terminal,
                    body,
                    "输入选项编号；或者输入文字，表示拒绝并告诉 Claude Code 应该怎么做。",
                    options,
                )
                .await
            }
            None => return Approval::Deny(Some(unavailable(run))),
        };
        match decision {
            Ok(ApprovalChoice::Allow | ApprovalChoice::AllowSite(_)) => Approval::Allow,
            Ok(ApprovalChoice::AllowAlways) => Approval::AllowAlways,
            Ok(ApprovalChoice::AllowTopic) => Approval::Deny(None),
            Ok(ApprovalChoice::Deny(reason)) => Approval::Deny(reason),
            Err(error) => Approval::Deny(Some(format!(
                "Could not ask the owner for permission ({error})."
            ))),
        }
    }

    async fn answer(
        &self,
        run: &RunContext,
        session: &SessionInfo,
        question: &Question,
    ) -> Option<String> {
        let context = self.prompt_context(run).await;
        let _wait = self.blocking_approval_guard(run);
        let answer = match self.destination(run) {
            Some(Destination::Html(surface)) => {
                html_question(surface, session, question, &context).await
            }
            Some(Destination::Terminal(terminal)) => {
                let mut body = format::question(Format::Plain, session, question, &context);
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
            None => Err(unavailable(run).into()),
        };
        match answer {
            Ok(answer) => answer,
            Err(_) => {
                tracing::warn!(
                    channel = origin_name(origin(run)),
                    "Could not deliver Claude Code question"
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
    Once,
    Topic,
    Always,
    Site(String),
}

#[derive(Debug, PartialEq, Eq)]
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
            Self::Once => vec![vec![allow, deny]],
            Self::Topic => vec![vec![allow, button("暂时允许", "session"), deny]],
            Self::Always => vec![vec![allow, button("始终允许", "always"), deny]],
            Self::Site(_) => vec![
                vec![allow, button("暂时允许此网站", "session")],
                vec![button("始终允许此网站", "site"), deny],
            ],
        }
    }

    pub(super) fn reply(&self, reply: Reply) -> Option<ApprovalChoice> {
        match reply {
            Reply::Button(data) => match data.as_str() {
                "allow" => Some(ApprovalChoice::Allow),
                "session" | "topic" if matches!(self, Self::Topic | Self::Site(_)) => {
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

/// Asks for a decision on an HTML surface until the owner answers.
///
/// `body` is Telegram HTML and `hint` plain text shown under it. A text reply denies with
/// that text as the reason.
pub(super) async fn html_approval(
    surface: HtmlSurface<'_>,
    body: &str,
    hint: &str,
    options: ApprovalOptions,
    context: &PromptContext,
) -> Result<ApprovalChoice, BoxError> {
    html_approval_with(surface, body, hint, options, context, |_| {}).await
}

pub(super) async fn html_approval_with(
    surface: HtmlSurface<'_>,
    body: &str,
    hint: &str,
    options: ApprovalOptions,
    context: &PromptContext,
    on_choice: impl FnOnce(&ApprovalChoice),
) -> Result<ApprovalChoice, BoxError> {
    let prompt = Prompt {
        html: body.into(),
        buttons: options.buttons(),
    };
    let mut asking = surface.ask(&prompt, hint, context).await?;
    let approval = loop {
        if let Some(approval) = options.reply(asking.reply().await?) {
            break approval;
        }
    };
    on_choice(&approval);
    close(asking, body, &approval.outcome()).await;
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
    surface: HtmlSurface<'_>,
    session: &SessionInfo,
    question: &Question,
    context: &PromptContext,
) -> Result<Option<String>, BoxError> {
    let body = format::question(Format::Html, session, question, context);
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
    let mut asking = surface.ask(&prompt, hint, context).await?;
    let answer = loop {
        match asking.reply().await? {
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
                selected[index] = !selected[index];
                prompt.buttons = question_buttons(question, &selected);
                asking.edit(&prompt, hint).await?;
            }
        }
    };
    let outcome = answer
        .as_ref()
        .map_or_else(|| "已跳过".to_owned(), |text| format!("回答：{text}"));
    close(asking, &body, &outcome).await;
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
