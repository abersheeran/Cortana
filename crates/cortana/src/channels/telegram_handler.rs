use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use cortana_channel_telegram::{Button, Chat, Handler, Incoming, Prompt, Reply, escape_html};
use cortana_core::BoxError;
use cortana_topic::RouteHint;
use tokio::{task::JoinSet, time};

use crate::{
    app::App,
    claude_prompts::button,
    hub::{External, RetopicTarget, StopTarget, Submission, Surface, TopicStatus},
};

pub(super) struct TelegramHandler {
    app: Arc<App>,
    cards: Mutex<JoinSet<()>>,
}

impl TelegramHandler {
    pub(super) fn new(app: Arc<App>) -> Self {
        Self {
            app,
            cards: Mutex::default(),
        }
    }

    async fn receive(&self, message: Incoming, chat: Chat) -> Result<Option<String>, BoxError> {
        let name = format!("telegram:{}", chat.id());
        let app = &self.app;
        app.hub
            .attach(&name, Surface::telegram(chat.clone(), message.is_private));
        let seq = app.hub.conversation(&name).owner_message();
        let input = message.text.trim_start();
        match input.trim_end() {
            "/new" => {
                app.hub.new_on_next_message(&name);
                return Ok(Some("好的，下一条消息会开启新话题。".into()));
            }
            "/topics" => return self.topics(name, chat, message.message_id).await,
            "/stop" => return self.stop(name, chat, message).await,
            "/move" => return self.move_message(name, chat, message).await,
            _ => (),
        }
        let explicit_new = input
            .strip_prefix("/new")
            .filter(|rest| rest.starts_with(char::is_whitespace));
        let mut submission = Submission::new(
            message.message_id.to_string(),
            explicit_new.map_or_else(|| message.text.clone(), |rest| rest.trim_start().to_owned()),
            if explicit_new.is_some() {
                RouteHint::New
            } else {
                RouteHint::Auto
            },
        );
        submission.allow_commands = explicit_new.is_none();
        submission.external = Some(External {
            message_id: message.message_id,
            owner_seq: seq,
            quoted: message.reply_to,
        });
        app.hub.submit(app, &name, submission).await?;
        Ok(None)
    }

    async fn topics(
        &self,
        name: String,
        chat: Chat,
        trigger: i64,
    ) -> Result<Option<String>, BoxError> {
        let topics = self.app.hub.topics(&self.app, &name, false).await?;
        let text = topic_list(&topics);
        let mut rows = stop_rows(&topics);
        if rows.is_empty() {
            return Ok(Some(text));
        }
        rows.push(vec![button("关闭", "cancel")]);
        self.card(
            chat,
            trigger,
            escape_html(&text),
            rows,
            CardAction::Stop(name),
        );
        Ok(None)
    }

    async fn stop(
        &self,
        name: String,
        chat: Chat,
        message: Incoming,
    ) -> Result<Option<String>, BoxError> {
        let app = &self.app;
        if let Some(quoted) = &message.reply_to {
            let Some(id) = app
                .topics
                .lookup_external_message(&name, quoted.message_id)
                .await?
            else {
                return Ok(Some("该话题没有运行中的任务。".into()));
            };
            return Ok(Some(stop_topic(app, &name, id).await?));
        }
        let topics = app.hub.topics(app, &name, false).await?;
        let mut running = topics.iter().filter(|topic| topic.state == "running");
        let Some(first) = running.next() else {
            return Ok(Some("当前没有在运行的话题。".into()));
        };
        if running.next().is_none() {
            return Ok(Some(stop_topic(app, &name, first.id).await?));
        }
        let mut rows = stop_rows(&topics);
        rows.push(vec![button("全部停止", "all"), button("取消", "cancel")]);
        self.card(
            chat,
            message.message_id,
            "要停止哪个话题？".into(),
            rows,
            CardAction::Stop(name),
        );
        Ok(None)
    }

    async fn move_message(
        &self,
        name: String,
        chat: Chat,
        message: Incoming,
    ) -> Result<Option<String>, BoxError> {
        let app = &self.app;
        let instruction = "请回复要移动的那条消息再发送 /move。";
        let Some(quoted) = message.reply_to else {
            return Ok(Some(instruction.into()));
        };
        let mut id = quoted.message_id.to_string();
        let mut routed = app.topics.lookup_routed_message(&name, &id).await?;
        if routed.is_none()
            && let Some(trigger) = app
                .topics
                .lookup_reply_trigger(&name, quoted.message_id)
                .await?
        {
            id = trigger.to_string();
            routed = app.topics.lookup_routed_message(&name, &id).await?;
        }
        let Some(routed) = routed else {
            return Ok(Some(instruction.into()));
        };
        let mut rows: Vec<_> = app
            .hub
            .topics(app, &name, false)
            .await?
            .into_iter()
            .filter(|topic| topic.id != routed.topic_id)
            .take(98)
            .map(|topic| vec![button(topic.title, topic.id.to_string())])
            .collect();
        rows.push(vec![button("作为新话题", "new"), button("取消", "cancel")]);
        self.card(
            chat,
            message.message_id,
            "要把这条消息移到哪个话题？".into(),
            rows,
            CardAction::Move { name, id },
        );
        Ok(None)
    }

    fn card(
        &self,
        chat: Chat,
        trigger: i64,
        html: String,
        buttons: Vec<Vec<Button>>,
        action: CardAction,
    ) {
        let app = self.app.clone();
        let mut cards = self.cards.lock().unwrap();
        while cards.try_join_next().is_some() {}
        cards.spawn(async move {
            if let Err(error) =
                show_card(&app, chat, trigger, Prompt { html, buttons }, action).await
            {
                tracing::debug!(%error, "Telegram topic card closed");
            }
        });
    }
}

#[async_trait]
impl Handler for TelegramHandler {
    async fn handle(&self, message: Incoming, chat: Chat) -> Option<String> {
        self.receive(message, chat)
            .await
            .unwrap_or_else(|error| Some(format!("Error: {error}")))
    }
}

enum CardAction {
    Stop(String),
    Move { name: String, id: String },
}

async fn show_card(
    app: &Arc<App>,
    chat: Chat,
    trigger: i64,
    prompt: Prompt,
    action: CardAction,
) -> Result<(), BoxError> {
    let mut asking = chat.ask(&prompt, Some(trigger)).await?;
    let selection = time::timeout(Duration::from_secs(300), asking.reply())
        .await
        .ok()
        .flatten();
    let result = match selection {
        Some(Reply::Button(selection))
            if selection != "cancel"
                && prompt
                    .buttons
                    .iter()
                    .flatten()
                    .any(|button| button.data == selection) =>
        {
            action
                .submit(app, &selection)
                .await
                .unwrap_or_else(|error| format!("操作失败：{error}"))
        }
        _ => "已关闭。".into(),
    };
    asking
        .close(&format!("{}\n\n{}", prompt.html, escape_html(&result)))
        .await
}

impl CardAction {
    async fn submit(self, app: &Arc<App>, selection: &str) -> Result<String, BoxError> {
        match self {
            Self::Stop(name) if selection == "all" => {
                let stopped = app.hub.stop(app, &name, StopTarget::All).await;
                Ok(if stopped.is_empty() {
                    "当前没有在运行的话题。"
                } else {
                    "已停止全部话题。"
                }
                .into())
            }
            Self::Stop(name) => stop_topic(app, &name, selection.parse()?).await,
            Self::Move { name, id } => {
                let target = if selection == "new" {
                    RetopicTarget::New
                } else {
                    RetopicTarget::Topic(selection.parse()?)
                };
                let topic = app.hub.retopic(app, &name, &id, target).await?;
                Ok(format!("已移到〔{}〕。", topic.title))
            }
        }
    }
}

async fn stop_topic(app: &App, conversation: &str, id: u64) -> Result<String, BoxError> {
    let topic = app.topics.get(conversation, id).await?;
    let stopped = app.hub.stop(app, conversation, StopTarget::Topic(id)).await;
    Ok(match topic {
        Some(topic) if !stopped.is_empty() => format!("已停止〔{}〕。", topic.title),
        _ => "该话题没有运行中的任务。".into(),
    })
}

fn stop_rows(topics: &[TopicStatus]) -> Vec<Vec<Button>> {
    topics
        .iter()
        .filter(|topic| topic.state == "running")
        .map(|topic| {
            vec![button(
                format!("停止〔{}〕", topic.title),
                topic.id.to_string(),
            )]
        })
        .collect()
}

pub(crate) fn topic_list(topics: &[TopicStatus]) -> String {
    if topics.is_empty() {
        return "当前没有活跃话题。".into();
    }
    let mut text = String::from("当前话题");
    for topic in topics {
        let status = match topic.state {
            "running" => "运行中",
            "queued" => "排队中",
            _ => "空闲",
        };
        use std::fmt::Write as _;
        let _ = write!(text, "\n- {} · {status}", topic.title);
    }
    text
}
