mod format;

use std::fmt::Write;

use async_trait::async_trait;
use cortana_channel_telegram::{Asking, Button, Client, Prompt, Reply};
use cortana_claude_code::{Approval, Approver, Permission, Question, SessionInfo};
use cortana_core::{BoxError, RunContext};
use cortana_live::origin;

use self::format::Format;
use crate::{CLI_TAPE, terminal::Terminal};

#[derive(Clone)]
pub(super) enum OwnerPrompts {
    Telegram(Client),
    Terminal(Terminal),
}

enum Destination<'a> {
    Telegram(&'a Client, i64),
    Terminal(&'a Terminal),
}

pub(super) fn telegram_chat_id(tape: &str) -> Option<i64> {
    tape.strip_prefix("telegram:")?.parse().ok()
}

impl OwnerPrompts {
    fn destination(&self, run: &RunContext) -> Option<Destination<'_>> {
        let tape = origin(run);
        match self {
            Self::Telegram(client) => Some(Destination::Telegram(client, telegram_chat_id(tape)?)),
            Self::Terminal(terminal) if tape == CLI_TAPE => Some(Destination::Terminal(terminal)),
            _ => None,
        }
    }
}

#[async_trait]
impl Approver for OwnerPrompts {
    async fn approve(
        &self,
        run: &RunContext,
        session: &SessionInfo,
        request: &Permission,
    ) -> Approval {
        let buttons = permission_buttons(request.can_always);
        let decision = match self.destination(run) {
            Some(Destination::Telegram(client, chat_id)) => {
                telegram_permission(client, chat_id, session, request, buttons).await
            }
            Some(Destination::Terminal(terminal)) => {
                let mut body = format::permission(Format::Plain, session, request);
                for (index, button) in buttons.iter().enumerate() {
                    let _ = write!(body, "\n{}. {}", index + 1, button.label);
                }
                body.push_str(
                    "\n输入选项编号；或者输入文字，表示拒绝并告诉 Claude Code 应该怎么做。",
                );
                terminal.ask(&body).await.map(|line| {
                    let reply = match choice_index(&line, buttons.len()) {
                        Some(index) => Reply::Button(buttons[index].data.clone()),
                        None => Reply::Text(line),
                    };
                    permission_reply(reply, request.can_always).expect("valid terminal reply")
                })
            }
            None => return Approval::Deny(Some(unavailable(run))),
        };
        decision.unwrap_or_else(|error| {
            Approval::Deny(Some(format!(
                "Could not ask the owner for permission ({error})."
            )))
        })
    }

    async fn answer(
        &self,
        run: &RunContext,
        session: &SessionInfo,
        question: &Question,
    ) -> Option<String> {
        let answer = match self.destination(run) {
            Some(Destination::Telegram(client, chat_id)) => {
                telegram_question(client, chat_id, session, question).await
            }
            Some(Destination::Terminal(terminal)) => {
                let mut body = format::question(Format::Plain, session, question);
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
            Err(error) => {
                tracing::warn!(%error, session = %session.id, origin = origin(run), "Could not deliver Claude Code question");
                None
            }
        }
    }
}

fn unavailable(run: &RunContext) -> String {
    format!("No owner prompt channel is available for {}.", origin(run))
}

fn button(label: impl Into<String>, data: impl Into<String>) -> Button {
    Button {
        label: label.into(),
        data: data.into(),
    }
}

fn permission_buttons(can_always: bool) -> Vec<Button> {
    let mut buttons = vec![button("允许", "allow")];
    if can_always {
        buttons.push(button("始终允许", "always"));
    }
    buttons.push(button("拒绝", "deny"));
    buttons
}

fn permission_reply(reply: Reply, can_always: bool) -> Option<Approval> {
    match reply {
        Reply::Button(data) => match data.as_str() {
            "allow" => Some(Approval::Allow),
            "always" if can_always => Some(Approval::AllowAlways),
            "deny" => Some(Approval::Deny(None)),
            _ => None,
        },
        Reply::Text(text) if text.trim().is_empty() => Some(Approval::Deny(None)),
        Reply::Text(text) => Some(Approval::Deny(Some(text))),
    }
}

async fn telegram_permission(
    client: &Client,
    chat_id: i64,
    session: &SessionInfo,
    request: &Permission,
    buttons: Vec<Button>,
) -> Result<Approval, BoxError> {
    let body = format::permission(Format::Html, session, request);
    let prompt = Prompt {
        html: format!("{body}\n\n<i>回复这条消息：拒绝，并告诉 Claude Code 应该怎么做。</i>"),
        buttons: vec![buttons],
    };
    let mut asking = client.ask(chat_id, &prompt).await?;
    let approval = loop {
        if let Some(approval) = permission_reply(asking.reply().await, request.can_always) {
            break approval;
        }
    };
    let outcome = match &approval {
        Approval::Allow => "已允许".to_owned(),
        Approval::AllowAlways => "已始终允许".to_owned(),
        Approval::Deny(None) => "已拒绝".to_owned(),
        Approval::Deny(Some(reason)) => format!("已拒绝：{reason}"),
    };
    close(asking, &body, &outcome).await;
    Ok(approval)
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

async fn telegram_question(
    client: &Client,
    chat_id: i64,
    session: &SessionInfo,
    question: &Question,
) -> Result<Option<String>, BoxError> {
    let body = format::question(Format::Html, session, question);
    let hint = if question.multi_select {
        "可以多选，选好后点「提交」。回复这条消息可以输入自定义答案。"
    } else {
        "回复这条消息可以输入自定义答案。"
    };
    let mut selected = vec![false; question.options.len()];
    let mut prompt = Prompt {
        html: format!("{body}\n\n<i>{hint}</i>"),
        buttons: question_buttons(question, &selected),
    };
    let mut asking = client.ask(chat_id, &prompt).await?;
    let answer = loop {
        match asking.reply().await {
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
                asking.edit(&prompt).await?;
            }
        }
    };
    let outcome = answer
        .as_ref()
        .map_or_else(|| "已跳过".to_owned(), |text| format!("回答：{text}"));
    close(asking, &body, &outcome).await;
    Ok(answer)
}

async fn close(asking: Asking, original: &str, outcome: &str) {
    let final_html = format!(
        "{original}\n\n<b>{}</b>",
        Format::Html.excerpt(outcome, 450)
    );
    if let Err(error) = asking.close(&final_html).await {
        tracing::warn!(%error, "Could not close Claude Code prompt");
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
