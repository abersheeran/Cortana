use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicI64, Ordering::SeqCst},
    },
    time::Duration,
};

use cortana_channel_telegram::TelegramConfig;
use cortana_core::{
    AssistantMessage, Delta, InMemoryTapeStore, LlmRequest, LlmResponse, Message, Model, ToolCall,
};
use cortana_live::LiveConfig;
use cortana_memory::Memory;
use cortana_skills::{Skills, SkillsConfig};
use cortana_topic::JudgeKind;
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, oneshot},
    task::JoinHandle,
    time,
};

use super::*;
use crate::{
    app::{AppSettings, INTERJECTION_FRAME},
    test_support::{BotApi, BotReply, Call, TOKEN, Temp, USER},
};

const BOT: i64 = USER + 1;

struct Judge;

#[async_trait]
impl Model for Judge {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let input = request
            .messages
            .last()
            .and_then(|message| match message {
                Message::User(text) => text
                    .rsplit_once("New message:\n")
                    .map(|(_, text)| text.trim()),
                _ => None,
            })
            .unwrap_or_default();
        let output = if request.system.starts_with("Give this topic a title") {
            "Internal title"
        } else if matches!(input, "beta" | "gamma" | "schedule") || input.starts_with("wait ") {
            "new"
        } else if request.system.contains("numbered candidate") {
            "invalid choice"
        } else {
            "continue"
        };
        Ok(answer(output))
    }
}

fn answer(text: &str) -> LlmResponse {
    LlmResponse {
        message: AssistantMessage {
            content: text.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[derive(Default)]
struct ModelScript {
    gates: HashMap<&'static str, Arc<Notify>>,
    started: Mutex<Vec<String>>,
}

impl ModelScript {
    fn new(gates: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            gates: gates
                .iter()
                .map(|&input| (input, Arc::new(Notify::new())))
                .collect(),
            ..Default::default()
        })
    }

    async fn saw(&self, text: &str) {
        time::timeout(Duration::from_secs(5), async {
            loop {
                if self.started.lock().unwrap().iter().any(|seen| seen == text) {
                    break;
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
    }
}

#[async_trait]
impl Model for ModelScript {
    async fn complete(
        &self,
        request: &LlmRequest,
        delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let latest = request
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::User(text) => Some(text.as_str()),
                _ => None,
            })
            .unwrap();
        self.started.lock().unwrap().push(latest.into());
        let tool_call = match latest {
            "alpha" => Some(("task_list", json!({}))),
            "schedule" if !matches!(request.messages.last(), Some(Message::Tool(_))) => {
                Some(("task_create", json!({"prompt":"offline work"})))
            }
            _ => None,
        };
        if let Some(gate) = self.gates.get(latest) {
            delta(Delta::Reasoning("tool planning".into()));
            gate.notified().await;
        }
        if let Some((name, arguments)) = tool_call {
            let mut response = answer("");
            response.message.tool_calls.push(ToolCall {
                id: "offline".into(),
                name: name.into(),
                arguments,
            });
            return Ok(response);
        }
        let text = if latest.starts_with("[Scheduled task") {
            "task complete".into()
        } else if latest.starts_with(INTERJECTION_FRAME) {
            "alpha and follow-up".into()
        } else {
            format!("reply {latest}")
        };
        delta(Delta::Text(text.clone()));
        Ok(answer(&text))
    }
}

struct Bot {
    _temp: Temp,
    app: Arc<App>,
    api: BotApi,
    updates: Arc<Mutex<Vec<Value>>>,
    next: AtomicI64,
    stop: oneshot::Sender<()>,
    poll: JoinHandle<Result<(), PollError>>,
    scheduler: JoinHandle<()>,
}

impl Bot {
    async fn start(model: Arc<dyn Model>) -> Self {
        let temp = Temp::new();
        let updates = Arc::new(Mutex::new(Vec::<Value>::new()));
        let feed = updates.clone();
        let next_sent = AtomicI64::new(100);
        let api = BotApi::start(move |call| {
            Some(match call.method.as_str() {
                "getUpdates" => {
                    let offset = call.body["offset"].as_i64().unwrap_or(0);
                    let updates: Vec<_> = feed
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|update| update["update_id"].as_i64().unwrap() >= offset)
                        .cloned()
                        .collect();
                    BotReply::ok(json!(updates))
                }
                "sendMessage" => BotReply::ok(json!({"message_id":next_sent.fetch_add(1, SeqCst)})),
                _ => BotReply::normal(call),
            })
        })
        .await;
        let skills = Skills::open(
            SkillsConfig {
                dir: temp.0.join("skills"),
                records: temp.0.join("skills.json"),
                git: "git".into(),
            },
            model.clone(),
        )
        .unwrap();
        let app = Arc::new(
            App::new(
                model,
                Arc::new(Judge),
                Arc::new(InMemoryTapeStore::default()),
                Memory::open(temp.0.join("memory")).unwrap(),
                AppSettings {
                    context_tokens: 64_000,
                    judge_kind: JudgeKind::OpenAi,
                    max_steps: Some(100),
                    persona: "Offline".into(),
                    live: LiveConfig {
                        tasks_path: temp.0.join("tasks.json"),
                        offset: Default::default(),
                        idle: Duration::ZERO,
                    },
                    claude_code: None,
                    files: None,
                    shell: None,
                    mcp: None,
                    skills,
                    home: None,
                    ask: None,
                },
            )
            .unwrap(),
        );
        let mut config = TelegramConfig::new(TOKEN, [USER].into());
        config.api_base = api.base.clone();
        let client = Client::new(&config).unwrap();
        let identity = client.get_me().await.unwrap();
        let channel = Arc::new(Telegram { client, identity });
        let owners = Arc::new(Owners::default());
        owners.bind_topics(&app);
        owners.set_telegram(Some(channel.clone()));
        let scheduler = tokio::spawn(
            app.live
                .clone()
                .run(app.agent.clone(), Arc::new(RouterOutbox(owners))),
        );
        let (stop, stopped) = oneshot::channel();
        let worker = app.clone();
        let poll = tokio::spawn(async move {
            channel
                .run(
                    worker,
                    Host::Desktop,
                    Box::new(|_| Box::pin(async {})),
                    stopped,
                )
                .await
        });
        Self {
            _temp: temp,
            app,
            api,
            updates,
            next: AtomicI64::new(1),
            stop,
            poll,
            scheduler,
        }
    }

    fn origin(&self) -> String {
        format!("telegram:{USER}")
    }

    fn message(&self, text: &str, reply_to: Option<(i64, bool)>) -> i64 {
        let id = self.next.fetch_add(1, SeqCst);
        let mut update = json!({"update_id":id, "message":{
            "message_id":id, "chat":{"id":USER,"type":"private"}, "from":{"id":USER},"text":text,
        }});
        if let Some((quote, bot)) = reply_to {
            update["message"]["reply_to_message"] = json!({
                "message_id":quote, "from":{"id":if bot { BOT } else { USER }}, "text":"quoted text",
            });
        }
        self.updates.lock().unwrap().push(update);
        id
    }

    async fn sent(&self, predicate: impl Fn(&Call) -> bool) -> (i64, Value) {
        self.api.wait("sendMessage", &predicate).await;
        let (index, call) = self
            .api
            .records("sendMessage")
            .into_iter()
            .enumerate()
            .find(|(_, call)| predicate(call))
            .unwrap();
        (index as i64 + 100, call.body)
    }

    async fn eyes(&self, message: i64, active: bool) {
        self.api
            .wait("setMessageReaction", |call| {
                call.body["message_id"] == message
                    && call.body["reaction"]
                        == if active {
                            json!([{"type":"emoji","emoji":"👀"}])
                        } else {
                            json!([])
                        }
            })
            .await;
    }

    async fn close(self) {
        let _ = self.stop.send(());
        time::timeout(Duration::from_secs(5), self.poll)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        self.app
            .hub
            .drain_prefix(&self.app, "telegram:", Duration::from_secs(2))
            .await;
        self.scheduler.abort();
        let _ = self.scheduler.await;
    }
}

#[tokio::test]
async fn telegram_routes_quotes_tracks_reactions_and_only_types_on_text() {
    let model = ModelScript::new(&["alpha", "beta", "gamma"]);
    let bot = Bot::start(model.clone()).await;
    let alpha = bot.message("alpha", None);
    bot.eyes(alpha, true).await;
    model.saw("alpha").await;
    assert!(bot.api.records("sendChatAction").is_empty());
    let next = bot.message("follow-up", Some((alpha, false)));
    bot.eyes(next, true).await;
    time::timeout(Duration::from_secs(5), async {
        while bot
            .app
            .topics
            .lookup_external_message(&bot.origin(), next)
            .await
            .unwrap()
            .is_none()
        {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    model.gates["alpha"].notify_one();
    let (alpha_reply, reply) = bot
        .sent(|call| call.body["text"] == "alpha and follow-up")
        .await;
    assert!(reply.get("reply_parameters").is_none());
    bot.eyes(alpha, false).await;
    bot.eyes(next, false).await;
    assert_eq!(bot.api.records("sendChatAction").len(), 1);
    assert_eq!(
        bot.app
            .topics
            .lookup_external_message(&bot.origin(), alpha_reply)
            .await
            .unwrap(),
        Some(1)
    );

    let beta = bot.message("beta", None);
    model.saw("beta").await;
    let gamma = bot.message("gamma", None);
    model.saw("gamma").await;
    assert_eq!(
        bot.app.hub.activity(&bot.app, &bot.origin())["turns"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    model.gates["beta"].notify_one();
    let (_, reply) = bot.sent(|call| call.body["text"] == "reply beta").await;
    assert_eq!(reply["reply_parameters"]["message_id"], beta);
    bot.eyes(beta, false).await;
    model.gates["gamma"].notify_one();
    let (_, reply) = bot.sent(|call| call.body["text"] == "reply gamma").await;
    assert_eq!(reply["reply_parameters"]["message_id"], gamma);
    bot.eyes(gamma, false).await;

    assert_eq!(
        bot.app
            .topics
            .lookup_external_message(&bot.origin(), beta)
            .await
            .unwrap(),
        Some(2)
    );
    assert_eq!(
        bot.app
            .topics
            .lookup_external_message(&bot.origin(), gamma)
            .await
            .unwrap(),
        Some(3)
    );
    let quoted = bot.message("continue alpha", Some((alpha_reply, true)));
    let (_, reply) = bot
        .sent(|call| call.body["text"] == "reply continue alpha")
        .await;
    assert!(reply.get("reply_parameters").is_none());
    bot.eyes(quoted, false).await;
    assert_eq!(
        bot.app
            .topics
            .lookup_external_message(&bot.origin(), quoted)
            .await
            .unwrap(),
        Some(1)
    );

    let uncertain = bot.message("uncertain", None);
    let (_, reply) = bot
        .sent(|call| {
            call.body["text"]
                .as_str()
                .is_some_and(|text| text.ends_with("reply uncertain"))
        })
        .await;
    assert_eq!(reply["text"], "reply uncertain");
    bot.eyes(uncertain, false).await;
    bot.close().await;
}

#[tokio::test]
async fn telegram_task_result_quotes_its_topic_trigger_and_maps_every_reply() {
    let model = ModelScript::new(&["busy"]);
    let bot = Bot::start(model.clone()).await;
    let busy = bot.message("busy", None);
    model.saw("busy").await;
    let schedule = bot.message("schedule", None);
    let (reply, result) = bot
        .sent(|call| {
            call.body["text"]
                .as_str()
                .is_some_and(|text| text.contains("[Task #1] task complete"))
        })
        .await;
    assert_eq!(result["text"], "[Task #1] task complete");
    assert_eq!(result["reply_parameters"]["message_id"], schedule);
    time::timeout(Duration::from_secs(5), async {
        loop {
            if bot
                .app
                .topics
                .lookup_external_message(&bot.origin(), reply)
                .await
                .unwrap()
                == Some(2)
            {
                break;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        bot.app
            .agent
            .tape(bot.origin())
            .entries()
            .await
            .unwrap()
            .iter()
            .all(|entry| entry.meta["source"] != "task")
    );
    assert_eq!(
        bot.app.hub.activity(&bot.app, &bot.origin())["turns"],
        json!([busy.to_string()])
    );
    model.gates["busy"].notify_one();
    bot.eyes(busy, false).await;
    bot.close().await;
}

#[tokio::test]
async fn telegram_stop_targets_the_quoted_message_or_all_running_and_queued_replies() {
    let model = ModelScript::new(&["wait A", "wait B", "wait C", "wait D", "wait E"]);
    let bot = Bot::start(model.clone()).await;
    let a = bot.message("wait A", None);
    model.saw("wait A").await;
    let b = bot.message("wait B", None);
    model.saw("wait B").await;
    let c = bot.message("wait C", None);
    model.saw("wait C").await;

    bot.message("/stop", Some((a, false)));
    bot.eyes(a, false).await;
    let (_, stopped) = bot
        .sent(|call| call.body["text"] == "已停止当前回复。")
        .await;
    assert!(stopped.get("reply_markup").is_none());
    assert_eq!(
        bot.app.hub.activity(&bot.app, &bot.origin())["turns"],
        json!([b.to_string(), c.to_string()])
    );
    bot.message("/stop", Some((a, false)));
    bot.sent(|call| call.body["text"] == "这条消息已经处理完了。")
        .await;

    let d = bot.message("wait D", None);
    model.saw("wait D").await;
    let queued = bot.message("wait E", None);
    bot.eyes(queued, true).await;
    time::timeout(Duration::from_secs(5), async {
        while bot.app.hub.activity(&bot.app, &bot.origin())["queued"] != 1 {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    bot.message("/stop", None);
    for id in [b, c, d, queued] {
        bot.eyes(id, false).await;
    }
    bot.app.hub.wait_idle(&bot.origin()).await;
    assert!(
        !model
            .started
            .lock()
            .unwrap()
            .iter()
            .any(|text| text == "wait E")
    );
    bot.message("/stop", None);
    bot.sent(|call| call.body["text"] == "当前没有在进行的回复。")
        .await;
    assert_eq!(
        bot.api.matching("sendMessage", |call| call.body["text"]
            == "已停止当前回复。"
            && call.body.get("reply_markup").is_none()),
        2
    );
    bot.close().await;
}

#[tokio::test]
async fn telegram_removed_commands_arrive_as_normal_messages() {
    let bot = Bot::start(ModelScript::new(&[])).await;
    for input in ["/new", "/new keep this text", "/topics", "/move"] {
        let message = bot.message(input, None);
        bot.sent(|call| call.body["text"] == format!("reply {input}"))
            .await;
        bot.eyes(message, false).await;
    }
    bot.close().await;
}
