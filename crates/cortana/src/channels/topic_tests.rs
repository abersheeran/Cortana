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
    test_support::{BotApi, BotReply, Call, TOKEN, Temp, USER},
};

const BOT: i64 = USER + 1;
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGM4IScHAAK2AQU0pnWqAAAAAElFTkSuQmCC";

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
        Self::start_with_files(Temp::new(), model, true).await
    }

    async fn start_with_files(temp: Temp, model: Arc<dyn Model>, files: bool) -> Self {
        let updates = Arc::new(Mutex::new(Vec::<Value>::new()));
        let feed = updates.clone();
        let next_sent = AtomicI64::new(100);
        let next_media = AtomicI64::new(1000);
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
                "sendPhoto" | "sendDocument" => {
                    BotReply::ok(json!({"message_id":next_media.fetch_add(1, SeqCst)}))
                }
                "getFile" if call.body["file_id"] == "photo" => {
                    BotReply::ok(json!({"file_path":"photos/fixture.png","file_size":69}))
                }
                "getFile" => BotReply {
                    status: "404 Not Found",
                    body: json!({"ok":false}),
                },
                "download" => BotReply {
                    status: "200 OK",
                    body: json!(PNG),
                },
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
        let owners = Arc::new(Owners::default());
        let app = Arc::new(
            App::new(
                model.clone(),
                Arc::new(Judge),
                Arc::new(InMemoryTapeStore::default()),
                Memory::open(temp.0.join("memory")).unwrap(),
                AppSettings {
                    data_dir: temp.0.clone(),
                    context_tokens: 64_000,
                    compact_model: model,
                    compact_timeout: Duration::from_secs(60),
                    judge_kind: JudgeKind::OpenAi,
                    max_steps: Some(100),
                    persona: "Offline".into(),
                    live: LiveConfig {
                        tasks_path: temp.0.join("tasks.json"),
                        offset: Default::default(),
                        idle: Duration::ZERO,
                    },
                    claude_code: None,
                    file_delivery: Some((
                        owners.clone(),
                        crate::policy::LocalPolicy {
                            files_enabled: files,
                            ..crate::test_support::local_policy(&temp.0)
                        },
                    )),
                    files: files.then(|| {
                        let mut policy = crate::test_support::local_policy(&temp.0);
                        policy.file_rules.ask.push(
                            crate::policy::FilePattern::parse(
                                temp.0.join("approved.txt").to_str().unwrap(),
                                None,
                            )
                            .unwrap(),
                        );
                        cortana_files::Files::new(
                            cortana_files::FilesConfig::default(),
                            Arc::new(crate::file_prompts::FileAuthorizer {
                                owners: owners.clone(),
                                policy,
                            }),
                        )
                    }),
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
        owners.bind_app(&app);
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

    fn approve(&self, prompt: i64) {
        let id = self.next.fetch_add(1, SeqCst);
        self.updates
            .lock()
            .unwrap()
            .push(json!({"update_id":id, "callback_query":{
                "id":id.to_string(), "data":"allow", "from":{"id":USER},
                "message":{"message_id":prompt,"chat":{"id":USER,"type":"private"}},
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

struct MediaModel(Mutex<Vec<LlmRequest>>);

#[async_trait]
impl Model for MediaModel {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        self.0.lock().unwrap().push(request.clone());
        let latest = request
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::User(text) => Some(text.as_str()),
                _ => None,
            })
            .unwrap();
        let task = latest.starts_with("[Scheduled task");
        if matches!(request.messages.last(), Some(Message::Tool(_))) {
            return Ok(answer(if task {
                "task file sent"
            } else {
                "handled attachment"
            }));
        }
        if latest.contains("[image attached]") {
            assert!(
                request
                    .user_images
                    .values()
                    .flatten()
                    .any(|image| image.data == PNG)
            );
        }
        let path = if task {
            latest
                .split_once("fixture-upload ")
                .map(|(_, path)| path.trim())
        } else {
            latest.lines().find_map(|line| {
                line.split_once(" — ")
                    .and_then(|(_, item)| item.strip_suffix(" [image attached]"))
            })
        };
        let Some(path) = path else {
            return Ok(answer("handled failure note"));
        };
        assert!(request.tools.iter().any(|tool| tool.name == "send_file"));
        let mut response = answer("");
        let (name, arguments) = if latest.starts_with("queue attachment") {
            (
                "task_create",
                json!({"prompt":format!("fixture-upload {path}")}),
            )
        } else {
            (
                "send_file",
                json!({"path":path,"caption":"**offline upload**","as_document":task}),
            )
        };
        response.message.tool_calls.push(ToolCall {
            id: "fixture".into(),
            name: name.into(),
            arguments,
        });
        Ok(response)
    }
}

impl Bot {
    fn photo(&self, chat: i64, caption: Option<&str>, file_id: &str, quote: Option<i64>) -> i64 {
        let id = self.next.fetch_add(1, SeqCst);
        self.updates.lock().unwrap().push(json!({"update_id":id, "message":{
            "message_id":id, "chat":{"id":chat,"type": if chat > 0 { "private" } else { "group" }},
            "from":{"id":USER}, "caption":caption,
            "photo":[{"file_id":file_id, "file_unique_id":file_id,"width":1,"height":1}],
            "reply_to_message":quote.map(|id| json!({"message_id":id,"from":{"id":BOT, "is_bot":true}})),
        }}));
        id
    }
}

#[tokio::test]
async fn telegram_owner_media_and_task_uploads_use_the_origin_and_record_reply_ids() {
    let model = Arc::new(MediaModel(Mutex::default()));
    let bot = Bot::start(model.clone()).await;
    let id = bot.photo(USER, Some("/stop"), "photo", None);
    bot.api.wait("sendPhoto", |_| true).await;
    let photo = &bot.api.records("sendPhoto")[0].body;
    assert_eq!(photo["photo"], PNG);
    assert_eq!(photo["chat_id"], USER.to_string());
    assert_eq!(photo["caption"], "<b>offline upload</b>");
    assert_eq!(photo["parse_mode"], "HTML");
    bot.sent(|call| call.body["text"] == "handled attachment")
        .await;
    let photo_id = 1000;
    let origin = bot.origin();
    let topic = bot
        .app
        .topics
        .lookup_external_message(&origin, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        bot.app
            .topics
            .lookup_external_message(&origin, photo_id)
            .await
            .unwrap(),
        Some(topic)
    );
    let tape = bot.app.agent.tape(origin.as_str());
    let entries = tape.entries().await.unwrap();
    let attachments = entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Event { name, data } if name == "user_attachments" => Some(data),
            _ => None,
        })
        .unwrap();
    assert_eq!(attachments["caption"], "/stop");
    assert_eq!(attachments["message_id"], id.to_string());
    assert!(attachments["attachments"][0]["image_file"].is_string());
    let send = entries
        .iter()
        .find_map(|entry| match &entry.kind {
            EntryKind::Event { name, data } if name == "file_send" => Some(data),
            _ => None,
        })
        .unwrap();
    assert_eq!(send["basis"], "auto");
    assert_eq!(send["kind"], "photo");
    assert_eq!(send["message_id"], photo_id);
    assert_eq!(send["is_error"], false);
    assert_eq!(send["interrupted"], false);
    assert!(!serde_json::to_string(&entries).unwrap().contains(PNG));

    let task_trigger = bot.photo(USER, Some("queue attachment"), "photo", Some(photo_id));
    bot.api.wait("sendDocument", |_| true).await;
    let document = &bot.api.records("sendDocument")[0].body;
    assert_eq!(document["document"], PNG);
    assert_eq!(document["chat_id"], USER.to_string());
    assert_eq!(document["reply_parameters"]["message_id"], task_trigger);
    bot.sent(|call| {
        call.body["text"]
            .as_str()
            .is_some_and(|text| text.contains("task file sent"))
    })
    .await;

    bot.app.hub.wait_idle(&origin).await;
    let requests = model.0.lock().unwrap().len();
    bot.photo(USER, None, "missing", None);
    bot.sent(|call| {
        call.body["text"]
            .as_str()
            .is_some_and(|text| text.contains("附件未能处理"))
    })
    .await;
    assert_eq!(model.0.lock().unwrap().len(), requests);
    bot.close().await;
}

#[tokio::test]
async fn telegram_group_attachment_send_requires_owner_approval_and_text_denies() {
    let bot = Bot::start(Arc::new(MediaModel(Mutex::default()))).await;
    let group = -27;
    let id = bot.photo(group, Some("@ExampleBot send attachment"), "photo", None);
    let (prompt, body) = bot
        .sent(|call| {
            call.body["text"]
                .as_str()
                .is_some_and(|text| text.contains("文件发送请求"))
        })
        .await;
    let card = body["text"].as_str().unwrap();
    assert!(card.contains("文件将发送到群聊"));
    assert!(card.contains("offline upload"));
    assert!(card.contains("字节"));
    assert_eq!(body["reply_parameters"]["message_id"], id);
    assert_eq!(
        body["reply_markup"]["inline_keyboard"][0][0]["text"],
        "允许"
    );
    let buttons = body["reply_markup"]["inline_keyboard"][0]
        .as_array()
        .unwrap();
    assert_eq!(buttons.len(), 2);
    assert_eq!(buttons[1]["text"], "拒绝");
    bot.sent(|call| call.body["text"] == "handled attachment")
        .await;
    bot.app.hub.wait_idle(&format!("telegram:{group}")).await;
    let update = bot.next.fetch_add(1, SeqCst);
    bot.updates
        .lock()
        .unwrap()
        .push(json!({"update_id":update,"message":{
            "message_id":update,"chat":{"id":group,"type":"group"},"from":{"id":USER},
            "text":"改在私聊发送","reply_to_message":{"message_id":prompt, "from":{"id":BOT}},
        }}));
    bot.sent(|call| call.body["text"] == "handled failure note")
        .await;
    assert!(bot.api.records("sendPhoto").is_empty());
    let entries = bot
        .app
        .agent
        .tape(format!("telegram:{group}"))
        .entries()
        .await
        .unwrap();
    assert!(entries.iter().any(
        |entry| matches!(&entry.kind, EntryKind::Event { name, data }
        if name == "file_send" && data["basis"] == "denied" && data["is_error"] == true)
    ));
    assert!(entries.iter().any(
        |entry| matches!(&entry.kind, EntryKind::Message(Message::Tool(result))
        if !result.is_error && result.content.starts_with("Approval pending"))
    ));
    assert!(
        entries
            .iter()
            .any(|entry| entry.meta["source"] == "approval"
                && entry.meta["owner_note"] == "改在私聊发送")
    );
    bot.close().await;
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

struct DeferredFileModel(std::path::PathBuf);

#[async_trait]
impl Model for DeferredFileModel {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        match request.messages.last() {
            Some(Message::Tool(result)) => {
                assert!(!result.is_error && result.content.starts_with("Approval pending"));
                Ok(answer("File write pending"))
            }
            Some(Message::User(text)) if text.starts_with("[Approval update: ") => {
                assert!(text.contains("Decision: approved by owner\nStatus: ok"));
                Ok(answer("Approved file write finished"))
            }
            Some(Message::User(text)) if text.starts_with("[Scheduled task") => {
                let mut response = answer("");
                response.message.tool_calls.push(ToolCall {
                    id: "telegram-write".into(),
                    name: "file_write".into(),
                    arguments: json!({"path":self.0, "content":"approved via Telegram"}),
                });
                Ok(response)
            }
            _ => panic!("unexpected Telegram model request"),
        }
    }
}

#[tokio::test]
async fn telegram_task_card_can_be_approved_after_completion_without_an_inbound_message() {
    let temp = Temp::new();
    let time = now();
    let origin = format!("telegram:{USER}");
    std::fs::write(
        temp.0.join("tasks.json"),
        json!({
            "next_id":2,
            "tasks":[{"id":1, "origin":origin, "prompt":"Write a local test file", "created":time,
            "start":"now", "next":time, "every_minutes":null}]
        })
        .to_string(),
    )
    .unwrap();
    let path = temp.0.join("approved.txt");
    let bot = Bot::start_with_files(temp, Arc::new(DeferredFileModel(path.clone())), true).await;
    let (prompt, card) = bot
        .sent(|call| {
            call.body["text"]
                .as_str()
                .is_some_and(|text| text.contains("文件写入请求"))
        })
        .await;
    assert!(card["text"].as_str().unwrap().contains("来源：后台任务"));
    bot.sent(|call| call.body["text"] == "[Task #1] File write pending")
        .await;
    assert!(!path.exists());
    bot.approve(prompt);
    bot.api
        .wait("editMessageText", |call| {
            call.body["message_id"] == prompt
                && call.body["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("已允许"))
        })
        .await;
    bot.sent(|call| call.body["text"] == "Approved file write finished")
        .await;
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "approved via Telegram"
    );
    let entries = bot.app.agent.tape(origin).entries().await.unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry.meta["source"] == "approval")
            .count(),
        1
    );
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
    let d = bot.message("wait D", None);
    model.saw("wait D").await;
    let origin = bot.origin();
    let state = bot.app.hub.activity(&bot.app, &origin);
    assert_eq!(state["turns"], json!([a, b, c, d].map(|id| id.to_string())));
    assert_eq!(state["queued"], 0);

    bot.message("/start", None);
    let queued = bot.message("wait E", Some((d, false)));
    bot.eyes(queued, true).await;
    time::timeout(Duration::from_secs(5), async {
        while bot.app.hub.activity(&bot.app, &origin)["queued"] != 2 {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    bot.message("/stop", Some((a, false)));
    bot.eyes(a, false).await;
    let (_, stopped) = bot
        .sent(|call| call.body["text"] == "已停止当前回复。")
        .await;
    assert!(stopped.get("reply_markup").is_none());
    let state = bot.app.hub.activity(&bot.app, &origin);
    assert_eq!(state["turns"], json!([b, c, d].map(|id| id.to_string())));
    assert_eq!(state["queued"], 2);
    bot.message("/stop", Some((a, false)));
    bot.sent(|call| call.body["text"] == "这条消息已经处理完了。")
        .await;

    bot.message("/stop", None);
    for id in [b, c, d, queued] {
        bot.eyes(id, false).await;
    }
    bot.app.hub.wait_idle(&origin).await;
    let state = bot.app.hub.activity(&bot.app, &origin);
    assert_eq!(state["turns"], json!([]));
    assert_eq!(state["queued"], 0);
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

struct DeferredSendModel {
    path: std::path::PathBuf,
    active_gate: Option<Arc<Notify>>,
    saw_pending: Notify,
}

#[async_trait]
impl Model for DeferredSendModel {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        if let Some(update) = request
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::User(text) if text.starts_with("[Approval update: ") => Some(text),
                _ => None,
            })
        {
            return Ok(answer(if update.contains("file changed before delivery") {
                "File changed before delivery."
            } else {
                assert!(update.contains("Sent as document"));
                "File approval completed."
            }));
        }
        if let Some(Message::Tool(_)) = request.messages.last() {
            let pending = request
                .messages
                .iter()
                .rev()
                .take(2)
                .map(|message| match message {
                    Message::Tool(result) => {
                        assert!(
                            !result.is_error && result.content.starts_with("Approval pending (")
                        );
                        result.content.split_once(')').unwrap().0
                    }
                    _ => panic!("expected two tool results"),
                })
                .collect::<Vec<_>>();
            assert_eq!(pending[0], pending[1]);
            self.saw_pending.notify_one();
            if let Some(gate) = &self.active_gate {
                gate.notified().await;
                let mut response = answer("");
                response.message.tool_calls.push(ToolCall {
                    id: "next-step".into(),
                    name: "task_list".into(),
                    arguments: json!({}),
                });
                return Ok(response);
            }
            return Ok(answer("File send is pending."));
        }
        assert!(
            request
                .tools
                .iter()
                .any(|spec| spec.name == "send_file"
                    && spec.description.contains("Approval pending"))
        );
        let mut response = answer("");
        response.message.tool_calls = ["upload-a", "upload-b"].map(|id| ToolCall {
            id: id.into(), name: "send_file".into(),
            arguments: json!({"path":self.path,"caption":"**approved file**","as_document":true}),
        }).into();
        Ok(response)
    }
}

#[tokio::test]
async fn deferred_send_file_delivers_during_or_after_the_turn_and_deduplicates_cards() {
    for during in [true, false] {
        let temp = Temp::new();
        let path = temp.0.join("protected.txt");
        std::fs::write(&path, b"approved fixture bytes").unwrap();
        let gate = during.then(|| Arc::new(Notify::new()));
        let model = Arc::new(DeferredSendModel {
            path,
            active_gate: gate.clone(),
            saw_pending: Notify::new(),
        });
        let bot = Bot::start_with_files(temp, model.clone(), false).await;
        let trigger = bot.message("Send the fixture", None);
        let (prompt, card) = bot
            .sent(|call| {
                call.body["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("文件发送请求"))
            })
            .await;
        assert_eq!(card["reply_parameters"]["message_id"], trigger);
        time::timeout(Duration::from_secs(5), model.saw_pending.notified())
            .await
            .unwrap();

        let origin = bot.origin();
        if !during {
            bot.sent(|call| call.body["text"] == "File send is pending.")
                .await;
            bot.app.hub.wait_idle(&origin).await;
        }
        assert!(bot.api.records("sendDocument").is_empty());
        bot.approve(prompt);
        bot.api.wait("sendDocument", |_| true).await;
        if let Some(gate) = gate {
            time::timeout(Duration::from_secs(5), async {
                while bot.app.approvals.queued_updates(&origin) == 0 {
                    time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            gate.notify_one();
        }
        bot.sent(|call| call.body["text"] == "File approval completed.")
            .await;
        bot.app.hub.wait_idle(&origin).await;

        let documents = bot.api.records("sendDocument");
        assert_eq!(documents.len(), 1);
        let body = &documents[0].body;
        assert_eq!(body["caption"], "<b>approved file</b>");
        assert_eq!(body["chat_id"], USER.to_string());
        if !during {
            assert_eq!(body["reply_parameters"]["message_id"], trigger);
        }
        assert_eq!(
            bot.api
                .records("sendMessage")
                .iter()
                .filter(|call| call.body["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("文件发送请求")))
                .count(),
            1
        );
        let topic = bot
            .app
            .topics
            .lookup_external_message(&origin, trigger)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            bot.app
                .topics
                .lookup_external_message(&origin, 1000)
                .await
                .unwrap(),
            Some(topic)
        );
        let entries = bot.app.agent.tape(origin.as_str()).entries().await.unwrap();
        let audits = entries
            .iter()
            .filter_map(|entry| match &entry.kind {
                EntryKind::Event { name, data } if name == "file_send" => Some(data),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0]["basis"], "owner");
        assert_eq!(audits[0]["message_id"], 1000);
        let original = entries
            .iter()
            .find(|entry| {
                matches!(&entry.kind, EntryKind::Message(Message::User(text))
            if text == "Send the fixture")
            })
            .unwrap();
        let update = entries
            .iter()
            .find(|entry| entry.meta["source"] == "approval")
            .unwrap();
        assert_eq!(original.meta["run_id"] == update.meta["run_id"], during);
        bot.close().await;
    }
}

#[tokio::test]
async fn deferred_send_file_rejects_a_retargeted_path_after_approval() {
    use std::os::unix::fs::symlink;

    let temp = Temp::new();
    let path = temp.0.join("alias.txt");
    let first = temp.0.join("one.txt");
    let second = temp.0.join("two.txt");
    std::fs::write(&first, "first").unwrap();
    std::fs::write(&second, "other").unwrap();
    symlink(&first, &path).unwrap();
    let bot = Bot::start_with_files(
        temp,
        Arc::new(DeferredSendModel {
            path: path.clone(),
            active_gate: None,
            saw_pending: Notify::new(),
        }),
        false,
    )
    .await;
    bot.message("Send the fixture", None);
    let (prompt, _) = bot
        .sent(|call| {
            call.body["text"]
                .as_str()
                .is_some_and(|text| text.contains("文件发送请求"))
        })
        .await;
    bot.sent(|call| call.body["text"] == "File send is pending.")
        .await;
    let origin = bot.origin();
    bot.app.hub.wait_idle(&origin).await;
    std::fs::remove_file(&path).unwrap();
    symlink(second, path).unwrap();
    bot.approve(prompt);
    bot.sent(|call| call.body["text"] == "File changed before delivery.")
        .await;
    assert!(bot.api.records("sendDocument").is_empty());
    let entries = bot.app.agent.tape(origin).entries().await.unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| matches!(&entry.kind, EntryKind::Event {name, data}
        if name == "file_send" && data["basis"] == "owner" && data["is_error"] == true))
    );
    bot.close().await;
}
