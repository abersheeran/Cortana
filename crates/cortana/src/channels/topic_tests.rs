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
use cortana_live::{LiveConfig, TaskRetryPolicy};
use cortana_memory::Memory;
use cortana_skills::{Skills, SkillsConfig};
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

#[derive(Default)]
struct Judge(Mutex<Vec<LlmRequest>>);

#[async_trait]
impl Model for Judge {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        self.0.lock().unwrap().push(request.clone());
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
        } else if input.starts_with("How far along?")
            && request.system.contains("numbered candidate")
        {
            "ambiguous 1,2"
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

fn latest_user(request: &LlmRequest) -> &str {
    request
        .messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::User(text) => Some(text.as_str()),
            _ => None,
        })
        .unwrap()
}

fn incoming_body(text: &str) -> &str {
    let text = crate::app::strip_interjection_frame(text).unwrap_or(text);
    if let Some((_, body)) = text
        .strip_prefix("[Telegram reply context.")
        .and_then(|text| text.split_once("\n[End Telegram reply context]\n\n"))
    {
        body
    } else {
        text
    }
}

#[derive(Default)]
struct ModelScript {
    gates: HashMap<&'static str, Arc<Notify>>,
    requests: Mutex<Vec<LlmRequest>>,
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
                if self
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|request| incoming_body(latest_user(request)) == text)
                {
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
        let latest = latest_user(request);
        let input = incoming_body(latest);
        self.requests.lock().unwrap().push(request.clone());
        let mut gate_key = input;
        let tool_call = match input {
            "alpha" => Some(("task_list", json!({}))),
            "schedule" if !matches!(request.messages.last(), Some(Message::Tool(_))) => {
                Some(("task_create", json!({"prompt":"offline work"})))
            }
            "send a progress update" => {
                if matches!(request.messages.last(), Some(Message::Tool(_))) {
                    gate_key = "after progress";
                    Some(("task_list", json!({})))
                } else {
                    Some(("reply", json!({"text": "Working on it"})))
                }
            }
            _ => None,
        };
        if let Some(gate) = self.gates.get(gate_key) {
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
            format!("reply {input}")
        };
        delta(Delta::Text(text.clone()));
        Ok(answer(&text))
    }
}

struct Bot {
    _temp: Temp,
    app: Arc<App>,
    judge: Arc<Judge>,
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
        let judge = Arc::new(Judge::default());
        let app = Arc::new(
            App::new(
                model.clone(),
                judge.clone(),
                Arc::new(InMemoryTapeStore::default()),
                Memory::open(temp.0.join("memory")).unwrap(),
                AppSettings {
                    data_dir: temp.0.clone(),
                    context_tokens: 64_000,
                    compact_model: model,
                    compact_timeout: Duration::from_secs(60),
                    max_steps: Some(100),
                    persona: "Offline".into(),
                    live: LiveConfig {
                        tasks_path: temp.0.join("tasks.json"),
                        offset: Default::default(),
                        idle: Duration::ZERO,
                        retry: TaskRetryPolicy::default(),
                    },
                    claude_code: None,
                    shell_approval: None,
                    configured_default: None,
                    claude_code_approval: None,
                    codex: None,
                    codex_approval: None,
                    dsh: None,
                    dsh_approval: None,
                    layerfs: None,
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
            judge,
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
        self.message_in(USER, text, reply_to.map(|(quote, bot)| json!({
            "message_id":quote, "from":{"id":if bot { BOT } else { USER }}, "text":"quoted text",
        })))
    }

    fn message_in(&self, chat: i64, text: &str, reply_to: Option<Value>) -> i64 {
        let id = self.next.fetch_add(1, SeqCst);
        let update = json!({"update_id":id, "message":{
            "message_id":id, "chat":{"id":chat,"type":if chat > 0 { "private" } else { "group" }},
            "from":{"id":USER}, "text":text, "reply_to_message":reply_to,
        }});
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

    async fn queued_interjection(&self) {
        time::timeout(Duration::from_secs(5), async {
            while self.app.hub.activity(&self.app, &self.origin())["queued"] != 1 {
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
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
            .drain_prefix(&self.app, "telegram:", Duration::from_secs(2), false)
            .await
            .unwrap();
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
        let (name, arguments) = if incoming_body(latest).starts_with("queue attachment") {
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
async fn telegram_reply_context_distinguishes_identical_answers_and_user_messages() {
    use crate::{
        desktop::Desktop,
        hub::{Submission, Surface},
        owner_scope::{OWNER_SPACE, TelegramPolicy},
    };
    use cortana_topic::RouteHint;

    let model = Arc::new(ModelScript::default());
    let bot = Bot::start(model.clone()).await;
    bot.app
        .set_telegram_policy(TelegramPolicy {
            enabled: true,
            sole_allowed_user: Some(USER),
        })
        .await;
    let earlier_user = bot.message("identical question", None);
    bot.eyes(earlier_user, false).await;
    let later_user = bot.message("identical question", None);
    bot.eyes(later_user, false).await;
    let sent = bot.api.records("sendMessage");
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].body["text"], sent[1].body["text"]);
    let (earlier_answer, _) = bot
        .sent(|call| call.body["text"] == "reply identical question")
        .await;

    let long_answer_quote = format!(
        "Telegram's answer text {}\nTAIL_MARKER_LONG_QUOTE",
        "a".repeat(2600)
    );
    let to_bot = bot.message_in(
        USER,
        "explain that answer",
        Some(json!({
            "message_id":earlier_answer, "from":{"id":BOT, "is_bot":true}, "text":long_answer_quote
        })),
    );
    bot.eyes(to_bot, false).await;
    let to_user = bot.message_in(
        USER,
        "explain that question",
        Some(json!({
            "message_id":earlier_user, "from":{"id":USER}, "text":"Telegram's question text"
        })),
    );
    bot.eyes(to_user, false).await;
    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert_eq!(latest_user(&requests[0]), "identical question");
        assert_eq!(latest_user(&requests[1]), "identical question");
        assert!(
            matches!(&requests[1].messages[1], Message::Assistant(message)
            if message.content == "reply identical question")
        );
        let messages = &requests[2].messages;
        assert!(matches!(&messages[1], Message::Assistant(message)
            if message.content == format!("[telegram_msg_id: {earlier_answer}]\nreply identical question")));
        assert!(matches!(&messages[3], Message::Assistant(message)
            if message.content == "reply identical question"));
        let user = latest_user(&requests[2]);
        assert!(user.contains(&format!(
            "Cortana's message [telegram_msg_id: {earlier_answer}]"
        )));
        assert!(user.contains("historical reference only"));
        assert!(user.contains("> Telegram's answer text "));
        assert!(user.contains("> TAIL_MARKER_LONG_QUOTE\n"));
        assert_eq!(incoming_body(user), "explain that answer");

        assert_eq!(
            requests[3].messages[0],
            Message::User(format!(
                "[telegram_msg_id: {earlier_user}]\nidentical question"
            ))
        );
        assert_eq!(
            requests[3].messages[2],
            Message::User("identical question".into())
        );
        let user = latest_user(&requests[3]);
        assert!(user.contains(&format!(
            "an earlier user message in this conversation [telegram_msg_id: {earlier_user}]"
        )));
        assert!(user.contains("> Telegram's question text"));
    }
    {
        let judge = bot.judge.0.lock().unwrap();
        let routes: Vec<_> = judge
            .iter()
            .filter(|request| latest_user(request).contains("New message:\n"))
            .collect();
        assert_eq!(routes.len(), 1, "known active quotes route directly");
        assert!(latest_user(routes[0]).contains("New message:\nidentical question"));
        assert!(
            judge
                .iter()
                .all(|request| !latest_user(request).contains("[telegram_msg_id:"))
        );
    }
    let entries = bot.app.agent.tape(OWNER_SPACE).entries().await.unwrap();
    let incoming: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message(Message::User(text)) if entry.meta["reply_to"].is_object() => {
                Some((text.as_str(), &entry.meta))
            }
            _ => None,
        })
        .collect();
    assert_eq!(incoming.len(), 2);
    assert_eq!(incoming[0].0, "explain that answer");
    assert_eq!(incoming[0].1["tg_message_id"], to_bot);
    assert_eq!(
        incoming[0].1["reply_to"],
        json!({
            "channel":bot.origin(), "message_id":earlier_answer, "from_bot":true, "text":long_answer_quote
        })
    );
    let (desktop, _frames) = Desktop::channel();
    bot.app.hub.attach(DESKTOP_TAPE, Surface::Desktop(desktop));
    bot.app
        .hub
        .submit(
            &bot.app,
            DESKTOP_TAPE,
            Submission::new("desk-1".into(), "continue here".into(), RouteHint::Auto),
        )
        .await
        .unwrap();
    time::timeout(Duration::from_secs(5), bot.app.hub.wait_idle(DESKTOP_TAPE))
        .await
        .unwrap();
    {
        let requests = model.requests.lock().unwrap();
        let desktop = &requests[4];
        assert_eq!(latest_user(desktop), "continue here");
        assert!(matches!(&desktop.messages[1], Message::Assistant(message)
            if message.content == format!("[telegram_msg_id: {earlier_answer}]\nreply identical question")));
        assert_eq!(
            desktop.messages[0],
            Message::User(format!(
                "[telegram_msg_id: {earlier_user}]\nidentical question"
            ))
        );
    }
    bot.close().await;
}

#[tokio::test]
async fn telegram_reply_context_keeps_captions_on_revive_and_facts_for_unregistered_group_quotes() {
    let model = Arc::new(ModelScript::default());
    let bot = Bot::start(model.clone()).await;
    let channel = bot.origin();
    let old = now() - 48 * 3_600 * 1_000;
    let ledger = bot.app.agent.tape(format!("{channel}~topics"));
    ledger.event("topic_open", json!({
        "topic":1, "tape":channel, "at":old, "fallback_title":"Saved photo", "channel":channel
    })).await.unwrap();
    ledger
        .event(
            "topic_sent",
            json!({
                "topic":1, "messages":[710], "at":old, "channel":channel
            }),
        )
        .await
        .unwrap();
    let tape = bot.app.agent.tape(channel.as_str());
    let entry = tape
        .append(
            EntryKind::Message(Message::Assistant(answer("saved photo").message)),
            Value::Null,
        )
        .await
        .unwrap();
    crate::reply_context::record_sent(
        &tape,
        &channel,
        &[710],
        SentTarget::Assistant { entry_id: entry.id },
    )
    .await;
    assert!(
        bot.app
            .topics
            .get(&channel, 1)
            .await
            .unwrap()
            .unwrap()
            .dormant
    );

    let revive = bot.message_in(USER, "continue the photo", Some(json!({
        "message_id":710, "from":{"id":BOT, "is_bot":true}, "caption":"Telegram carried the photo caption",
        "photo":[{"file_id":"no-download","file_unique_id":"no-download","width":1,"height":1}]
    })));
    bot.eyes(revive, false).await;
    assert_eq!(
        bot.app
            .topics
            .lookup_external_message(&channel, revive)
            .await
            .unwrap(),
        Some(1)
    );

    let group = -90;
    let start = bot.message_in(group, "@ExampleBot group warmup", None);
    bot.eyes(start, false).await;
    let other_bot = bot.message_in(
        group,
        "@ExampleBot discuss this",
        Some(json!({
            "message_id":710, "from":{"id":BOT+1, "is_bot":true}, "text":"another bot's message"
        })),
    );
    bot.eyes(other_bot, false).await;
    let non_bot = bot.message_in(
        group,
        "@ExampleBot what about this",
        Some(json!({
            "message_id":711, "from":{"id":USER+5, "is_bot":false},
            "photo":[{"file_id":"old-media","file_unique_id":"old-media","width":1,"height":1}]
        })),
    );
    bot.eyes(non_bot, false).await;

    {
        let judge = bot.judge.0.lock().unwrap();
        assert!(judge.iter().any(|request| {
            request.system.contains("OLD, DORMANT")
                && latest_user(request).contains("explicitly replied to / quoted")
                && latest_user(request)
                    .contains("Quoted message:\nTelegram carried the photo caption")
        }));
        assert!(judge.iter().any(|request| {
            latest_user(request).contains("Quoted message:\nanother bot's message")
                && !latest_user(request).contains("[telegram_msg_id:")
        }));
    }
    {
        let requests = model.requests.lock().unwrap();
        let revived = &requests[0];
        assert!(matches!(&revived.messages[0], Message::Assistant(message)
            if message.content == "[telegram_msg_id: 710]\nsaved photo"));
        assert!(latest_user(revived).contains("Cortana's message [telegram_msg_id: 710]"));
        assert!(latest_user(revived).contains("> Telegram carried the photo caption"));
        let external = latest_user(&requests[2]);
        assert!(external.contains("a bot message [telegram_msg_id: 710]"));
        assert!(external.contains("> another bot's message"));
        let media = latest_user(&requests[3]);
        assert!(media.contains("a non-bot message [telegram_msg_id: 711]"));
        assert!(media.contains("Telegram provided no message text or caption."));
        for message in [external, media] {
            assert!(message.contains("not matched in the current conversation window"));
            assert!(!message.contains("Cortana") && !message.contains("owner"));
        }
    }
    assert!(bot.api.records("getFile").is_empty());
    bot.close().await;
}

#[tokio::test]
async fn telegram_reply_context_is_preserved_when_clarification_resumes_the_original_input() {
    let model = Arc::new(ModelScript::default());
    let bot = Bot::start(model.clone()).await;
    let origin = bot.origin();
    for text in ["first topic", "beta"] {
        let id = bot.message(text, None);
        bot.eyes(id, false).await;
    }
    for original_quote in [true, false] {
        let trigger = bot.message_in(USER, "How far along?", original_quote.then(|| json!({
            "message_id":901, "from":{"id":BOT, "is_bot":true}, "text":"quoted original status"
        })));
        let (prompt_id, _) = bot
            .sent(|call| {
                call.body["reply_parameters"]["message_id"] == trigger
                    && call.body["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("你是指下面哪一件"))
            })
            .await;
        bot.eyes(trigger, false).await;
        let pending = bot
            .app
            .topics
            .pending_clarification(&origin)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pending.original_reply_to.is_some(), original_quote);
        let resume = bot.message_in(USER, "1", Some(json!({
            "message_id":prompt_id, "from":{"id":BOT, "is_bot":true},"text":"clarification question itself"
        })));
        bot.eyes(resume, false).await;
        {
            let requests = model.requests.lock().unwrap();
            let input = latest_user(requests.last().unwrap());
            assert_eq!(incoming_body(input), "How far along?");
            assert!(!input.contains("clarification question itself"));
            assert_eq!(input.contains("[telegram_msg_id: 901]"), original_quote);
            assert_eq!(input.contains("> quoted original status"), original_quote);
        }
        let tape = bot.app.agent.tape(pending.candidates[0].tape.as_str());
        let entries = tape.entries().await.unwrap();
        let restored = entries
            .iter()
            .find(|entry| entry.meta["tg_message_id"] == resume)
            .unwrap();
        assert_eq!(restored.meta["tg_message_ids"], json!([trigger]));
        assert_eq!(restored.meta["reply_to"].is_object(), original_quote);
        assert_eq!(
            restored.kind,
            EntryKind::Message(Message::User("How far along?".into()))
        );
    }
    bot.close().await;
}

#[tokio::test]
async fn telegram_reply_context_survives_tool_interjection_and_requeue_after_the_last_step() {
    let model = ModelScript::new(&["after progress", "progress follow-up"]);
    let bot = Bot::start(model.clone()).await;
    let first = bot.message("send a progress update", None);
    let (progress, _) = bot.sent(|call| call.body["text"] == "Working on it").await;
    // The second step waits after the tool has delivered the ID.
    let absorbed = bot.message("progress follow-up", Some((progress, true)));
    bot.queued_interjection().await;
    model.gates["after progress"].notify_one();
    model.saw("progress follow-up").await;
    let requeued = bot.message("late follow-up", Some((progress, true)));
    bot.queued_interjection().await;
    model.gates["progress follow-up"].notify_one();
    bot.eyes(first, false).await;
    bot.eyes(absorbed, false).await;
    bot.eyes(requeued, false).await;
    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        for request in &requests[2..] {
            assert!(request.messages.iter().any(|message| matches!(message, Message::Tool(result)
                if result.name == "reply" && result.content == format!("[telegram_msg_id: {progress}]\nSent."))));
            assert!(
                request
                    .messages
                    .iter()
                    .any(|message| matches!(message, Message::Tool(result)
                if result.name == "task_list" && !result.content.contains("[telegram_msg_id:")))
            );
            assert!(
                latest_user(request)
                    .contains(&format!("Cortana's message [telegram_msg_id: {progress}]"))
            );
        }
        assert!(
            latest_user(&requests[2])
                .starts_with(&format!("{INTERJECTION_FRAME}[Telegram reply context."))
        );
        assert!(latest_user(&requests[3]).starts_with("[Telegram reply context."));
        assert_eq!(incoming_body(latest_user(&requests[3])), "late follow-up");
    }
    let entries = bot.app.agent.tape(bot.origin()).entries().await.unwrap();
    for id in [absorbed, requeued] {
        let entry = entries
            .iter()
            .find(|entry| entry.meta["tg_message_id"] == id)
            .unwrap();
        assert_eq!(entry.meta["reply_to"]["message_id"], progress);
        assert!(
            matches!(&entry.kind, EntryKind::Message(Message::User(text)) if !text.contains("Telegram reply context"))
        );
    }
    bot.close().await;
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
    {
        let requests = model.0.lock().unwrap();
        let quoted = requests
            .iter()
            .find(|request| incoming_body(latest_user(request)).starts_with("queue attachment"))
            .unwrap();
        assert!(latest_user(quoted).contains("Cortana's message [telegram_msg_id: 1000]"));
        assert!(latest_user(quoted).contains("Telegram provided no message text or caption."));
        assert!(quoted.messages.iter().any(|message| matches!(message, Message::Tool(result)
            if result.name == "send_file" && result.content.starts_with("[telegram_msg_id: 1000]\n"))));
    }
    let entries = tape.entries().await.unwrap();
    assert!(entries.iter().any(
        |entry| matches!(&entry.kind, EntryKind::Event { name, data }
        if name == "telegram_sent" && data["message_ids"] == json!([1001])
        && data["channel"] == origin && data["call_id"] == "fixture" && data["run_id"].is_string()
        && data["assistant_entry_id"].is_null())
    ));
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
    let follow_up = bot.message("continue the task result", Some((reply, true)));
    bot.eyes(follow_up, false).await;
    {
        let requests = model.requests.lock().unwrap();
        let request = requests.last().unwrap();
        assert!(
            latest_user(request).contains(&format!("Cortana's message [telegram_msg_id: {reply}]"))
        );
        assert!(
            request
                .messages
                .iter()
                .any(|message| matches!(message, Message::Assistant(message)
            if message.content == format!("[telegram_msg_id: {reply}]\n[Task #1] task complete")))
        );
    }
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
            .requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| matches!(incoming_body(latest_user(request)), "wait E" | "/stop"))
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

#[cfg(unix)]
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
