use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicI64, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

use cortana_channel_telegram::TelegramConfig;
use cortana_core::{
    AssistantMessage, Delta, EntryKind, InMemoryTapeStore, LlmRequest, LlmResponse, Message, Model,
    ToolCall,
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
    hub::MOVE_IGNORE_FRAME,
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
        let output = if request.system.starts_with("Give this topic a title") {
            "已识别话题"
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
    moves: AtomicUsize,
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
        let moved = latest == "move me" && self.moves.fetch_add(1, SeqCst) > 0;
        if !moved && let Some(gate) = self.gates.get(latest) {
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

    fn click(&self, message_id: i64, data: &str) {
        let id = self.next.fetch_add(1, SeqCst);
        self.updates
            .lock()
            .unwrap()
            .push(json!({"update_id":id, "callback_query":{
                "id":id.to_string(), "from":{"id":USER},"data":data, "message":{
                    "message_id":message_id,"chat":{"id":USER,"type":"private"}
                }
            }}));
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

    bot.message("/new", None);
    bot.sent(|call| call.body["text"] == "好的，下一条消息会开启新话题。")
        .await;
    let beta = bot.message("beta", Some((alpha_reply, true)));
    model.saw("beta").await;
    let gamma = bot.message("/new gamma", None);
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
    assert!(reply["text"].as_str().unwrap().starts_with('〔'));
    bot.eyes(uncertain, false).await;
    bot.close().await;
}

#[tokio::test]
async fn telegram_task_result_quotes_its_topic_trigger_and_maps_every_reply() {
    let model = ModelScript::new(&["busy"]);
    let bot = Bot::start(model.clone()).await;
    let busy = bot.message("busy", None);
    model.saw("busy").await;
    let schedule = bot.message("/new schedule", None);
    let (reply, result) = bot
        .sent(|call| {
            call.body["text"]
                .as_str()
                .is_some_and(|text| text.contains("[Task #1] task complete"))
        })
        .await;
    assert!(result["text"].as_str().unwrap().starts_with('〔'));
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
        bot.app.hub.activity(&bot.app, &bot.origin())["turns"][0]["turn"],
        busy.to_string()
    );
    model.gates["busy"].notify_one();
    bot.eyes(busy, false).await;
    bot.close().await;
}

#[tokio::test]
async fn telegram_cards_move_and_stop_topics_without_blocking_the_chat_handler() {
    let model = ModelScript::new(&["move me", "wait A", "wait B"]);
    let bot = Bot::start(model.clone()).await;
    bot.message("/move", None);
    bot.sent(|call| call.body["text"] == "请回复要移动的那条消息再发送 /move。")
        .await;
    let original = bot.message("move me", None);
    model.saw("move me").await;

    let move_command = bot.message("/move", Some((original, false)));
    let (card, body) = bot
        .sent(|call| call.body["text"] == "要把这条消息移到哪个话题？")
        .await;
    assert_eq!(body["reply_parameters"]["message_id"], move_command);
    bot.click(card, "new");
    let (_, moved_reply) = bot.sent(|call| call.body["text"] == "reply move me").await;
    assert_eq!(moved_reply["reply_parameters"]["message_id"], original);
    let old = bot.app.agent.tape(bot.origin()).entries().await.unwrap();
    assert!(old.iter().any(|entry| matches!(&entry.kind, EntryKind::Message(Message::User(text)) if text == MOVE_IGNORE_FRAME)));
    assert_eq!(model.moves.load(SeqCst), 2);
    assert_eq!(
        bot.app
            .topics
            .lookup_external_message(&bot.origin(), original)
            .await
            .unwrap(),
        Some(2)
    );

    let a = bot.message("/new wait A", None);
    model.saw("wait A").await;
    let b = bot.message("/new wait B", None);
    model.saw("wait B").await;
    bot.message("/topics", None);
    let (card, body) = bot
        .sent(|call| {
            call.body["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("当前话题"))
        })
        .await;
    assert!(body["text"].as_str().unwrap().contains("运行中"));
    assert_eq!(
        body["reply_markup"]["inline_keyboard"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    bot.click(card, "cancel");
    bot.api
        .wait("editMessageText", |call| call.body["message_id"] == card)
        .await;
    bot.message("/stop", None);
    let (card, body) = bot
        .sent(|call| call.body["text"] == "要停止哪个话题？")
        .await;
    let buttons = body["reply_markup"]["inline_keyboard"].as_array().unwrap();
    assert_eq!(buttons.last().unwrap()[0]["text"], "全部停止");
    bot.click(card, "all");
    bot.eyes(a, false).await;
    bot.eyes(b, false).await;
    bot.api
        .wait("editMessageText", |call| {
            call.body["message_id"] == card
                && call.body["text"]
                    .as_str()
                    .unwrap()
                    .contains("已停止全部话题")
        })
        .await;

    let quoted = bot.message("/new wait A", None);
    bot.eyes(quoted, true).await;
    bot.message("/stop", Some((quoted, false)));
    bot.eyes(quoted, false).await;
    bot.sent(|call| {
        call.body["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("已停止〔"))
    })
    .await;
    bot.message("/stop", None);
    bot.sent(|call| call.body["text"] == "当前没有在运行的话题。")
        .await;
    bot.close().await;
}
