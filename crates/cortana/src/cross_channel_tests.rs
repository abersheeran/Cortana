use std::{
    collections::{HashSet, VecDeque},
    fs,
    future::pending,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use cortana_channel_telegram::{Client, Incoming, Quoted, TelegramConfig};
use cortana_core::{
    AssistantMessage, BoxError, Delta, EntryKind, LlmRequest, LlmResponse, Message, Model,
    TapeStore, ToolCall,
};
use cortana_memory::Memory;
use cortana_shell::{Shell, ShellConfig};
use cortana_skills::{Skills, SkillsConfig};
use cortana_store_sqlite::SqliteTapeStore;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, ReadHalf, WriteHalf},
    sync::{Notify, oneshot},
    task::JoinHandle,
    time,
};

use crate::{
    app::{App, AppSettings},
    channels::{
        Channels, Host, RouterOutbox, handle_telegram_message, telegram_channel_from_client,
    },
    claude_prompts::Owners,
    config::Config,
    desktop::{DESKTOP_TAPE, Desktop, Server, status},
    owner_scope::{
        BLOCKED_OWNER_DESTINATION, OWNER_LEDGER, OWNER_SPACE, TapeTopic, TelegramPolicy,
    },
    policy::{ApprovalMode, ShellPolicy},
    test_support::{BotApi, BotReply, Call, TOKEN, Temp, USER, local_policy, no_processes},
};

const TIMEOUT: Duration = Duration::from_secs(5);
const PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGM4IScHAAK2AQU0pnWqAAAAAElFTkSuQmCC";

const FORBIDDEN_JARGON: &[&str] = &["话题", "切换话题", "#t", "topic"];

fn assert_no_topic_jargon(text: &str, context: &str) {
    let lower = text.to_ascii_lowercase();
    for forbidden in FORBIDDEN_JARGON {
        assert!(
            !lower.contains(forbidden),
            "forbidden topic jargon `{forbidden}` leaked in {context}: {text}"
        );
    }
}

fn call(name: &str, arguments: Value) -> ToolCall {
    static NEXT: AtomicI64 = AtomicI64::new(1);
    ToolCall {
        id: format!("call-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
        name: name.into(),
        arguments,
    }
}

struct ClosureModel<F>(F);

#[async_trait]
impl<F> Model for ClosureModel<F>
where
    F: Fn(&LlmRequest) -> Result<LlmResponse, BoxError> + Send + Sync,
{
    async fn complete(
        &self,
        request: &LlmRequest,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let response = (self.0)(request)?;
        if !response.message.content.is_empty() && response.message.tool_calls.is_empty() {
            on_delta(Delta::Text(response.message.content.clone()));
        }
        Ok(response)
    }
}

struct RecordingJudge {
    requests: Mutex<Vec<LlmRequest>>,
    handler: Box<dyn Fn(&LlmRequest) -> String + Send + Sync>,
}

impl RecordingJudge {
    fn new(handler: impl Fn(&LlmRequest) -> String + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            handler: Box::new(handler),
        })
    }

    fn requests(&self) -> Vec<LlmRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl Model for RecordingJudge {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        if request.system.starts_with("Give this topic a title") {
            let prompt = request
                .messages
                .last()
                .and_then(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .unwrap_or("");
            let title = if prompt.contains("部署") || prompt.contains("deploy") {
                "服务部署"
            } else if prompt.contains("发票") || prompt.contains("invoice") {
                "发票核对"
            } else if prompt.contains("日志") || prompt.contains("logs") {
                "线上日志排查"
            } else {
                "日常处理"
            };
            return Ok(LlmResponse {
                message: AssistantMessage {
                    content: title.into(),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        self.requests.lock().unwrap().push(request.clone());
        let answer = (self.handler)(request);
        Ok(LlmResponse {
            message: AssistantMessage {
                content: answer,
                ..Default::default()
            },
            ..Default::default()
        })
    }
}

fn judge_input(request: &LlmRequest) -> &str {
    request
        .messages
        .last()
        .and_then(|m| match m {
            Message::User(t) => t
                .rsplit_once("New message:\n")
                .or_else(|| t.rsplit_once("Owner's latest reply:\n"))
                .map(|(_, s)| s.trim()),
            _ => None,
        })
        .unwrap_or("")
}

fn judge_body(request: &LlmRequest) -> &str {
    request
        .messages
        .last()
        .and_then(|m| match m {
            Message::User(t) => Some(t.as_str()),
            _ => None,
        })
        .unwrap_or("")
}

struct Harness {
    stdin: WriteHalf<DuplexStream>,
    stdout: Lines<BufReader<ReadHalf<DuplexStream>>>,
    server: Arc<Server>,
    owners: Arc<Owners>,
    store: Arc<SqliteTapeStore>,
    tg_client: Client,
    tg_api: Arc<BotApi>,
    tg_online: Arc<AtomicBool>,
    running: JoinHandle<Result<(), BoxError>>,
    next_id: u64,
    next_tg_msg: AtomicI64,
    saved: VecDeque<Value>,
}

impl Harness {
    async fn start(
        temp: &Temp,
        model: Arc<dyn Model>,
        judge: Arc<dyn Model>,
        policy: TelegramPolicy,
        enable_shell: bool,
    ) -> Self {
        Self::start_with_mode(temp, model, judge, policy, enable_shell, ApprovalMode::Ask).await
    }

    async fn start_with_mode(
        temp: &Temp,
        model: Arc<dyn Model>,
        judge: Arc<dyn Model>,
        policy: TelegramPolicy,
        enable_shell: bool,
        shell_mode: ApprovalMode,
    ) -> Self {
        let next_sent_id = Arc::new(AtomicI64::new(500));
        let tg_online = Arc::new(AtomicBool::new(true));
        let online_flag = tg_online.clone();
        let sent_id = next_sent_id.clone();
        let tg_api = BotApi::start(move |call| {
            if !online_flag.load(Ordering::SeqCst)
                && matches!(
                    call.method.as_str(),
                    "sendMessage" | "sendDocument" | "sendPhoto"
                )
            {
                return Some(BotReply {
                    status: "503 Service Unavailable",
                    body: json!({"ok": false, "description": "offline"}),
                });
            }
            Some(match call.method.as_str() {
                "sendMessage" | "sendDocument" | "sendPhoto" => {
                    let id = sent_id.fetch_add(1, Ordering::SeqCst);
                    BotReply::ok(json!({"message_id": id}))
                }
                _ => BotReply::normal(call),
            })
        })
        .await;

        let mut tg_cfg = TelegramConfig::new(TOKEN, HashSet::from([USER]));
        tg_cfg.api_base = tg_api.base.clone();
        let tg_client = Client::new(&tg_cfg).unwrap();
        let tg_channel = telegram_channel_from_client(tg_client.clone()).await;

        let (desktop, frames) = Desktop::channel();
        let owners = Arc::new(Owners::new(Some(desktop.clone()), None));
        owners.set_telegram(Some(tg_channel));

        let home = temp.0.join("home");
        fs::create_dir_all(&home).unwrap();
        let local = local_policy(&home);
        let shell = enable_shell.then(|| {
            let policy = ShellPolicy {
                local: local.clone(),
                mode: shell_mode,
                rules: Default::default(),
                judge: None,
                rg_configured: false,
            };
            Shell::new(
                ShellConfig {
                    env: [("HOME".into(), home.display().to_string())].into(),
                    home: home.clone(),
                    timeout: Duration::from_secs(60),
                },
                Arc::new(crate::shell_prompts::ShellAuthorizer {
                    owners: owners.clone(),
                    policy,
                }),
            )
        });

        let store = Arc::new(SqliteTapeStore::open(temp.0.join("transcripts.db")).unwrap());
        let config_path = temp.0.join("config.toml");
        if !config_path.exists() {
            fs::write(
                &config_path,
                "timezone = \"+08:00\"\n[model]\nname = \"scripted\"\n[sleep]\nidle_minutes = 0\n",
            )
            .unwrap();
        }
        let config = Config::load(&config_path, false).unwrap();
        let status_json = status(&config_path, &config).unwrap();
        let memory = Arc::new(Memory::open(temp.0.join("memory")).unwrap());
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
                model.clone(),
                judge,
                store.clone(),
                (*memory).clone(),
                AppSettings {
                    data_dir: temp.0.clone(),
                    context_tokens: 100_000,
                    compact_model: model,
                    compact_timeout: Duration::from_secs(60),
                    max_steps: Some(20),
                    persona: String::new(),
                    live: config.live,
                    claude_code: None,
                    shell_approval: None,
                    configured_default: None,
                    claude_code_approval: None,
                    codex: None,
                    codex_approval: None,
                    dsh: None,
                    dsh_approval: None,
                    layerfs: None,
                    files: None,
                    file_delivery: Some((owners.clone(), local)),
                    shell,
                    mcp: None,
                    skills,
                    home: Some(home),
                    ask: Some(owners.clone()),
                },
            )
            .unwrap(),
        );
        owners.bind_app(&app);

        let outbox = Arc::new(RouterOutbox(owners.clone()));
        let channels = Channels::new(
            app.clone(),
            owners.clone(),
            Host::Desktop,
            temp.0.clone(),
            config_path,
            None,
        )
        .with_processes(no_processes);
        // Apply the test policy after Channels::new (which received None setup).
        app.set_telegram_policy(policy).await;

        let server = Arc::new(Server {
            desktop,
            app: app.clone(),
            store: store.clone(),
            status: status_json,
            mcp: None,
            mcp_configured: 0,
            outbox,
            channels,
        });

        let (client_in, server_in) = tokio::io::duplex(262_144);
        let (server_out, client_out) = tokio::io::duplex(262_144);
        let running = tokio::spawn(server.clone().serve(
            BufReader::new(server_in),
            server_out,
            frames,
            pending(),
        ));
        let mut harness = Self {
            stdin: tokio::io::split(client_in).1,
            stdout: BufReader::new(tokio::io::split(client_out).0).lines(),
            server,
            owners,
            store,
            tg_client,
            tg_api: Arc::new(tg_api),
            tg_online,
            running,
            next_id: 0,
            next_tg_msg: AtomicI64::new(100),
            saved: VecDeque::new(),
        };
        let ready = harness.read().await;
        assert_eq!(ready["event"], "ready");
        harness
    }

    async fn start_hosted(
        temp: &Temp,
        model: Arc<dyn Model>,
        judge: Arc<dyn Model>,
        tg_api: Arc<BotApi>,
        allowed_users: Vec<i64>,
        enable_shell: bool,
        shell_mode: ApprovalMode,
    ) -> Self {
        Self::start_hosted_custom(
            temp,
            model,
            judge,
            tg_api,
            allowed_users,
            enable_shell,
            shell_mode,
            false,
            no_processes,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_hosted_custom(
        temp: &Temp,
        model: Arc<dyn Model>,
        judge: Arc<dyn Model>,
        tg_api: Arc<BotApi>,
        allowed_users: Vec<i64>,
        enable_shell: bool,
        shell_mode: ApprovalMode,
        enable_files: bool,
        processes: fn() -> std::io::Result<String>,
    ) -> Self {
        let config_path = temp.0.join("config.toml");
        let users_toml = allowed_users
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        fs::write(
            &config_path,
            format!(
                "timezone = \"+08:00\"\n[model]\nname = \"scripted\"\n[sleep]\nidle_minutes = 0\n\n[telegram]\ntoken = \"{TOKEN}\"\napi_base = \"{}\"\nallowed_users = [{users_toml}]\n",
                tg_api.base
            ),
        )
        .unwrap();

        let mut tg_cfg = TelegramConfig::new(TOKEN, allowed_users.iter().copied().collect());
        tg_cfg.api_base = tg_api.base.clone();
        let tg_client = Client::new(&tg_cfg).unwrap();

        let (desktop, frames) = Desktop::channel();
        let owners = Arc::new(Owners::new(Some(desktop.clone()), None));

        let home = temp.0.join("home");
        fs::create_dir_all(&home).unwrap();
        let mut local = local_policy(&home);
        if enable_files {
            local.file_mode = shell_mode;
            local.files_enabled = true;
        }
        let files = enable_files.then(|| {
            cortana_files::Files::new(
                cortana_files::FilesConfig {
                    home: Some(home.clone()),
                    images_dir: temp.0.join("file-images"),
                    max_images: 3,
                },
                Arc::new(crate::file_prompts::FileAuthorizer {
                    owners: owners.clone(),
                    policy: local.clone(),
                }),
            )
        });
        let shell = enable_shell.then(|| {
            let policy = ShellPolicy {
                local: local.clone(),
                mode: shell_mode,
                rules: Default::default(),
                judge: None,
                rg_configured: false,
            };
            Shell::new(
                ShellConfig {
                    env: [("HOME".into(), home.display().to_string())].into(),
                    home: home.clone(),
                    timeout: Duration::from_secs(60),
                },
                Arc::new(crate::shell_prompts::ShellAuthorizer {
                    owners: owners.clone(),
                    policy,
                }),
            )
        });

        let store = Arc::new(SqliteTapeStore::open(temp.0.join("transcripts.db")).unwrap());
        let config = Config::load(&config_path, false).unwrap();
        let status_json = status(&config_path, &config).unwrap();
        let memory = Arc::new(Memory::open(temp.0.join("memory")).unwrap());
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
                model.clone(),
                judge,
                store.clone(),
                (*memory).clone(),
                AppSettings {
                    data_dir: temp.0.clone(),
                    context_tokens: 100_000,
                    compact_model: model,
                    compact_timeout: Duration::from_secs(60),
                    max_steps: Some(20),
                    persona: String::new(),
                    live: config.live,
                    claude_code: None,
                    shell_approval: None,
                    configured_default: None,
                    claude_code_approval: None,
                    codex: None,
                    codex_approval: None,
                    dsh: None,
                    dsh_approval: None,
                    layerfs: None,
                    files,
                    file_delivery: Some((owners.clone(), local)),
                    shell,
                    mcp: None,
                    skills,
                    home: Some(home),
                    ask: Some(owners.clone()),
                },
            )
            .unwrap(),
        );
        owners.bind_app(&app);

        let outbox = Arc::new(RouterOutbox(owners.clone()));
        let channels = Channels::new(
            app.clone(),
            owners.clone(),
            Host::Desktop,
            temp.0.clone(),
            config_path,
            config.telegram,
        )
        .with_processes(processes);

        let server = Arc::new(Server {
            desktop,
            app: app.clone(),
            store: store.clone(),
            status: status_json,
            mcp: None,
            mcp_configured: 0,
            outbox,
            channels,
        });

        let (client_in, server_in) = tokio::io::duplex(262_144);
        let (server_out, client_out) = tokio::io::duplex(262_144);
        let running = tokio::spawn(server.clone().serve(
            BufReader::new(server_in),
            server_out,
            frames,
            pending(),
        ));
        let mut harness = Self {
            stdin: tokio::io::split(client_in).1,
            stdout: BufReader::new(tokio::io::split(client_out).0).lines(),
            server,
            owners,
            store,
            tg_client,
            tg_api,
            tg_online: Arc::new(AtomicBool::new(true)),
            running,
            next_id: 0,
            next_tg_msg: AtomicI64::new(100),
            saved: VecDeque::new(),
        };
        let ready = harness.read().await;
        assert_eq!(ready["event"], "ready");
        harness
    }

    async fn read(&mut self) -> Value {
        let line = time::timeout(TIMEOUT, self.stdout.next_line())
            .await
            .expect("desktop server timed out")
            .unwrap()
            .expect("desktop server closed");
        serde_json::from_str(&line).unwrap()
    }

    async fn request(&mut self, method: &str, params: Option<Value>) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        let mut frame = json!({"id": id, "method": method});
        if let Some(params) = params {
            frame["params"] = params;
        }
        self.stdin
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        self.stdin.flush().await.unwrap();
        loop {
            let line = self.read().await;
            if line["id"] == id {
                return line;
            }
            self.saved.push_back(line);
        }
    }

    async fn result(&mut self, method: &str, params: Option<Value>) -> Value {
        let frame = self.request(method, params).await;
        assert!(frame["error"].is_null(), "RPC {method} failed: {frame}");
        frame["result"].clone()
    }

    async fn desktop_send(&mut self, id: &str, text: &str) {
        self.result("send", Some(json!({"message_id": id, "text": text})))
            .await;
    }

    async fn desktop_send_fire(&mut self, id: &str, text: &str) -> u64 {
        self.next_id += 1;
        let req_id = self.next_id;
        let frame = json!({
            "id": req_id,
            "method": "send",
            "params": {"message_id": id, "text": text},
        });
        self.stdin
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        self.stdin.flush().await.unwrap();
        req_id
    }

    async fn desktop_send_with_png(&mut self, id: &str, text: &str) {
        self.result(
            "send",
            Some(json!({
                "message_id": id,
                "text": text,
                "attachments": [{
                    "name": "shot.png",
                    "mime_type": "image/png",
                    "data_base64": PNG_BASE64,
                }]
            })),
        )
        .await;
    }

    async fn find(&mut self, mut predicate: impl FnMut(&Value) -> bool) -> Value {
        if let Some(idx) = self.saved.iter().position(&mut predicate) {
            return self.saved.remove(idx).unwrap();
        }
        loop {
            let frame = self.read().await;
            if predicate(&frame) {
                return frame;
            }
            self.saved.push_back(frame);
        }
    }

    async fn desktop_history(&mut self) -> Vec<Value> {
        self.result("history", None).await["items"]
            .as_array()
            .unwrap()
            .clone()
    }

    async fn tg_send_dm(&self, user_id: i64, text: &str) -> (i64, Option<String>) {
        let message_id = self.next_tg_msg.fetch_add(1, Ordering::SeqCst);
        let reply = self
            .tg_send_raw(user_id, user_id, true, message_id, text)
            .await;
        (message_id, reply)
    }

    async fn tg_send_raw(
        &self,
        chat_id: i64,
        user_id: i64,
        is_private: bool,
        message_id: i64,
        text: &str,
    ) -> Option<String> {
        self.tg_send_reply(chat_id, user_id, is_private, message_id, text, None)
            .await
    }

    async fn tg_send_reply(
        &self,
        chat_id: i64,
        user_id: i64,
        is_private: bool,
        message_id: i64,
        text: &str,
        reply_to: Option<Quoted>,
    ) -> Option<String> {
        let chat = self.tg_client.chat(chat_id);
        handle_telegram_message(
            &self.server.app,
            Incoming {
                chat_id,
                message_id,
                user_id,
                username: Some("owner".into()),
                is_private,
                text: text.into(),
                reply_to,
                attachments: Vec::new(),
            },
            chat,
        )
        .await
    }

    fn tg_sent_messages(&self) -> Vec<Call> {
        self.tg_api.records("sendMessage")
    }

    async fn wait_tg_sent_count(&self, expected: usize) -> Vec<Call> {
        time::timeout(TIMEOUT, async {
            loop {
                let sent = self.tg_sent_messages();
                if sent.len() >= expected {
                    return sent;
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for Telegram sendMessage")
    }

    async fn wait_all_idle(&self) {
        time::timeout(TIMEOUT, async {
            self.server.app.hub.wait_idle(DESKTOP_TAPE).await;
            self.server.app.hub.wait_idle(OWNER_SPACE).await;
            self.server
                .app
                .hub
                .wait_idle(&format!("telegram:{USER}"))
                .await;
        })
        .await
        .expect("timed out waiting for hub idle");
    }

    async fn set_policy(&self, policy: TelegramPolicy) {
        self.server.app.set_telegram_policy(policy).await;
    }

    async fn close(self) {
        drop(self.stdin);
        self.running.await.unwrap().unwrap();
    }
}

fn single_owner_policy(uid: i64) -> TelegramPolicy {
    TelegramPolicy {
        enabled: true,
        sole_allowed_user: Some(uid),
    }
}

#[tokio::test]
async fn desktop_and_sole_telegram_share_owner_space_and_keep_unrelated_chats_concurrent() {
    let temp = Temp::new();
    let hold_deploy = Arc::new(Notify::new());
    let deploy_started = Arc::new(Notify::new());
    let hold_c = hold_deploy.clone();
    let start_c = deploy_started.clone();

    struct ConcurrentModel {
        hold: Arc<Notify>,
        started: Arc<Notify>,
        requests: Mutex<Vec<LlmRequest>>,
    }

    #[async_trait]
    impl Model for ConcurrentModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            self.requests.lock().unwrap().push(request.clone());
            let last_user = request
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .unwrap_or("");
            let content = if last_user.contains("部署 API 服务") {
                "已准备 API 部署清单。"
            } else if last_user.contains("顺便把健康检查加上") {
                // Verify Desktop's prior context is in the SAME tape!
                assert!(
                    request.messages.iter().any(|m| matches!(
                        m,
                        Message::User(t) if t.contains("部署 API 服务")
                    )),
                    "Telegram continuation must inherit Desktop thread context: {:?}",
                    request.messages
                );
                "已在 API 部署中加入健康检查。"
            } else if last_user.contains("慢任务") {
                on_delta(Delta::Reasoning("working".into()));
                self.started.notify_one();
                self.hold.notified().await;
                "慢任务完成。"
            } else {
                "已处理独立请求。"
            };
            on_delta(Delta::Text(content.into()));
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: content.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model = Arc::new(ConcurrentModel {
        hold: hold_c,
        started: start_c,
        requests: Mutex::new(Vec::new()),
    });
    let judge = RecordingJudge::new(|req| {
        let input = judge_input(req);
        if input.contains("健康检查") {
            if req.system.contains("numbered candidate") {
                "1".into()
            } else {
                "continue".into()
            }
        } else {
            "new".into()
        }
    });

    let mut h = Harness::start(&temp, model, judge, single_owner_policy(USER), false).await;

    // 1. Desktop starts work A on shared OWNER_SPACE.
    h.desktop_send("d1", "帮我部署 API 服务").await;
    let d1_done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d1")
        .await;
    assert_eq!(d1_done["text"], "已准备 API 部署清单。");
    assert_no_topic_jargon(d1_done["text"].as_str().unwrap(), "desktop d1");

    // 2. Sole private Telegram DM continues work A automatically, replying to Telegram.
    h.tg_send_dm(USER, "顺便把健康检查加上").await;
    let sent = h.wait_tg_sent_count(1).await;
    let tg_text = sent[0].body["text"].as_str().unwrap();
    assert!(
        tg_text.contains("健康检查"),
        "unexpected tg text: {tg_text}"
    );
    assert_no_topic_jargon(tg_text, "telegram continuation");
    h.wait_all_idle().await;

    // Verify they ran on the same shared tape under OWNER_SPACE.
    let topics = h.server.app.topics.list(OWNER_SPACE, true).await.unwrap();
    assert_eq!(topics.len(), 1);
    assert_eq!(
        topics[0].last_owner_channel.as_deref(),
        Some(format!("telegram:{USER}").as_str())
    );

    // 3. Unrelated chats run concurrently on separate threads without blocking each other.
    h.desktop_send("slow", "执行慢任务").await;
    time::timeout(TIMEOUT, deploy_started.notified())
        .await
        .unwrap();
    h.desktop_send("fast", "今天天气不错，记个待办").await;
    let fast_done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "fast")
        .await;
    assert_eq!(fast_done["text"], "已处理独立请求。");
    // Slow turn is still running concurrently!
    assert_eq!(h.result("state", None).await["turns"], json!(["slow"]));
    hold_deploy.notify_one();
    let slow_done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "slow")
        .await;
    assert_eq!(slow_done["text"], "慢任务完成。");

    // Verify zero forbidden jargon across all emitted Desktop frames.
    for frame in &h.saved {
        if let Some(text) = frame["text"].as_str() {
            assert_no_topic_jargon(text, "desktop frame");
        }
    }

    // Verify reloaded Desktop history shows ONLY Desktop bubbles (d1, slow, fast) and NOT Telegram's bubble!
    let history = h.desktop_history().await;
    let texts: Vec<&str> = history
        .iter()
        .filter_map(|item| item["text"].as_str())
        .collect();
    assert!(texts.contains(&"帮我部署 API 服务"));
    assert!(texts.contains(&"已准备 API 部署清单。"));
    assert!(texts.contains(&"执行慢任务"));
    assert!(texts.contains(&"慢任务完成。"));
    assert!(!texts.iter().any(|t| t.contains("健康检查")));

    h.close().await;
}

#[tokio::test]
async fn cross_channel_interjection_early_reply_last_step_race_and_desktop_history_parity() {
    let temp = Temp::new();
    let step1_entered = Arc::new(Notify::new());
    let step1_release = Arc::new(Notify::new());
    let tg_step1_entered = Arc::new(Notify::new());
    let tg_step1_release = Arc::new(Notify::new());
    let last_step_entered = Arc::new(Notify::new());
    let last_step_release = Arc::new(Notify::new());

    struct InterjectModel {
        step1_entered: Arc<Notify>,
        step1_release: Arc<Notify>,
        tg_step1_entered: Arc<Notify>,
        tg_step1_release: Arc<Notify>,
        last_step_entered: Arc<Notify>,
        last_step_release: Arc<Notify>,
    }

    #[async_trait]
    impl Model for InterjectModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let has_tool_result = request
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool(_)));
            let all_users: Vec<&str> = request
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect();
            let first = all_users.first().copied().unwrap_or("");
            let last = all_users.last().copied().unwrap_or("");

            // Flow A: Desktop starts -> calls `reply` early -> Telegram supplements -> finishes on Telegram!
            if first.contains("桌面起手排查") && !has_tool_result {
                self.step1_entered.notify_one();
                self.step1_release.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call(
                            "reply",
                            json!({"text": "先在桌面回你一句：正在排查。"}),
                        )],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if first.contains("桌面起手排查") && has_tool_result {
                assert!(
                    last.contains("TG 补充：优先看 staging"),
                    "must absorb Telegram supplement: {all_users:?}"
                );
                let text = "已按 staging 查完并收尾。";
                on_delta(Delta::Text(text.into()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }

            // Flow B: Telegram starts -> calls dummy tool -> Desktop supplements -> finishes on Desktop!
            if first.contains("TG 起手分析") && !has_tool_result {
                self.tg_step1_entered.notify_one();
                self.tg_step1_release.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call("missing_offline_tool", json!({}))],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if first.contains("TG 起手分析") && has_tool_result {
                assert!(
                    last.contains("桌面补充：加上基准数据"),
                    "must absorb Desktop supplement: {all_users:?}"
                );
                let text = "已加上基准数据，分析结果在此。";
                on_delta(Delta::Text(text.into()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }

            // Flow C: Last-step race: Desktop runs 1-step turn -> Telegram supplements during final answer
            // -> Desktop gets final answer, Telegram supplement runs as NEXT turn and replies to Telegram!
            if last.contains("尾步竞态测试") {
                self.last_step_entered.notify_one();
                self.last_step_release.notified().await;
                let text = "桌面第一轮正常完成。";
                on_delta(Delta::Text(text.into()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("尾步后到达的 TG 补充") {
                let text = "收到尾步后补充，已在 TG 回复。";
                on_delta(Delta::Text(text.into()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }

            panic!("unexpected prompt: {all_users:?}");
        }
    }

    let model = Arc::new(InterjectModel {
        step1_entered: step1_entered.clone(),
        step1_release: step1_release.clone(),
        tg_step1_entered: tg_step1_entered.clone(),
        tg_step1_release: tg_step1_release.clone(),
        last_step_entered: last_step_entered.clone(),
        last_step_release: last_step_release.clone(),
    });
    let judge = RecordingJudge::new(|req| {
        let input = judge_input(req);
        if input.contains("TG 补充") || input.contains("桌面补充") || input.contains("尾步后到达")
        {
            if req.system.contains("numbered candidate") {
                "1".into()
            } else {
                "continue".into()
            }
        } else {
            "new".into()
        }
    });

    let mut h = Harness::start(&temp, model, judge, single_owner_policy(USER), false).await;

    // --- Flow A: Desktop -> early reply -> Telegram supplement -> reply delivered to Telegram ---
    h.desktop_send("a1", "桌面起手排查").await;
    time::timeout(TIMEOUT, step1_entered.notified())
        .await
        .unwrap();
    h.tg_send_dm(USER, "TG 补充：优先看 staging").await;
    step1_release.notify_one();

    // Live Desktop must see early `reply` AND a clean silent turn_finished (text: null)!
    let early = h
        .find(|f| f["event"] == "message" && f["kind"] == "reply")
        .await;
    assert_eq!(early["text"], "先在桌面回你一句：正在排查。");
    let a1_finish = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "a1")
        .await;
    assert!(
        a1_finish["text"].is_null(),
        "Desktop must not get TG final reply: {a1_finish}"
    );
    assert!(a1_finish["error"].is_null());
    assert_eq!(a1_finish["cancelled"], false);

    // Telegram gets the final reply!
    let sent = h.wait_tg_sent_count(1).await;
    assert!(
        sent[0].body["text"]
            .as_str()
            .unwrap()
            .contains("已按 staging 查完并收尾")
    );
    h.wait_all_idle().await;

    // --- Flow B: Telegram starts -> Desktop supplements -> reply delivered to Desktop ---
    h.tg_send_dm(USER, "TG 起手分析").await;
    time::timeout(TIMEOUT, tg_step1_entered.notified())
        .await
        .unwrap();
    h.desktop_send("b_desktop", "桌面补充：加上基准数据").await;
    tg_step1_release.notify_one();

    // Live Desktop receives turn_started + final reply for "b_desktop"!
    h.find(|f| f["event"] == "turn_started" && f["turn"] == "b_desktop")
        .await;
    let b_finish = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "b_desktop")
        .await;
    assert_eq!(b_finish["text"], "已加上基准数据，分析结果在此。");
    h.wait_all_idle().await;
    // Telegram did NOT get Flow B's final reply (still only 1 sent message).
    assert_eq!(h.tg_sent_messages().len(), 1);

    // --- Flow C: Last-step race ---
    h.desktop_send("c_last", "尾步竞态测试").await;
    time::timeout(TIMEOUT, last_step_entered.notified())
        .await
        .unwrap();
    h.tg_send_dm(USER, "尾步后到达的 TG 补充").await;
    last_step_release.notify_one();

    // Desktop STILL receives its own final answer!
    let c_finish = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "c_last")
        .await;
    assert_eq!(c_finish["text"], "桌面第一轮正常完成。");
    // Unabsorbed Telegram supplement runs as the next turn on the same thread and replies to Telegram!
    let sent = h.wait_tg_sent_count(2).await;
    assert!(
        sent[1].body["text"]
            .as_str()
            .unwrap()
            .contains("收到尾步后补充")
    );
    h.wait_all_idle().await;

    // --- Live vs Reloaded Desktop History Parity ---
    let history = h.desktop_history().await;
    let pairs: Vec<(&str, &str)> = history
        .iter()
        .map(|item| {
            (
                item["role"].as_str().unwrap(),
                item["text"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("owner", "桌面起手排查"),
            ("cortana", "先在桌面回你一句：正在排查。"),
            ("owner", "桌面补充：加上基准数据"),
            ("cortana", "已加上基准数据，分析结果在此。"),
            ("owner", "尾步竞态测试"),
            ("cortana", "桌面第一轮正常完成。"),
        ]
    );
    assert_eq!(history[1]["source"], "reply");

    h.close().await;
}

#[tokio::test]
async fn dormant_evidence_revival_vs_fresh_context_active_work_immunity_and_memory_isolation() {
    let temp = Temp::new();
    let old_ms = 1_700_000_000_000u64;
    let task_started = Arc::new(Notify::new());
    let task_release = Arc::new(Notify::new());

    struct DormantModel {
        task_started: Arc<Notify>,
        task_release: Arc<Notify>,
    }

    #[async_trait]
    impl Model for DormantModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            _on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let last = request
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .unwrap_or("");
            if last.contains("执行离线长任务") {
                self.task_started.notify_one();
                self.task_release.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "离线长任务完成".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: "好的。".into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    // Seed private owner MEMORY.md note and an >48h old topic #1 (dormant) + topic #3 (has running background task!).
    fs::create_dir_all(temp.0.join("memory")).unwrap();
    fs::write(
        temp.0.join("memory/MEMORY.md"),
        "# Notes\n- Q3 税务报表在主账本里，上次卡在折旧核对。\n",
    )
    .unwrap();
    {
        let store = SqliteTapeStore::open(temp.0.join("transcripts.db")).unwrap();
        store
            .append(
                OWNER_LEDGER,
                EntryKind::Event {
                    name: "owner_bind".into(),
                    data: json!({"telegram_user_id": USER}),
                },
                Value::Null,
            )
            .await
            .unwrap();
        store
            .append(
                OWNER_LEDGER,
                EntryKind::Event {
                    name: "topic_open".into(),
                    data: json!({
                        "topic": 1,
                        "tape": "owner",
                        "at": old_ms,
                        "fallback_title": "Q3 税务报表核对",
                        "channel": "desktop",
                    }),
                },
                Value::Null,
            )
            .await
            .unwrap();
        store
            .append(
                OWNER_LEDGER,
                EntryKind::Event {
                    name: "topic_title".into(),
                    data: json!({
                        "topic": 1,
                        "title": "Q3 税务报表核对",
                    }),
                },
                Value::Null,
            )
            .await
            .unwrap();
        store
            .append(
                OWNER_LEDGER,
                EntryKind::Event {
                    name: "topic_open".into(),
                    data: json!({
                        "topic": 3,
                        "tape": "owner~t3",
                        "at": old_ms,
                        "fallback_title": "离线长任务线程",
                        "channel": "desktop",
                    }),
                },
                Value::Null,
            )
            .await
            .unwrap();
        store
            .append(
                OWNER_LEDGER,
                EntryKind::Event {
                    name: "topic_title".into(),
                    data: json!({
                        "topic": 3,
                        "title": "离线长任务线程",
                    }),
                },
                Value::Null,
            )
            .await
            .unwrap();
        store
            .append(
                "owner",
                EntryKind::Message(Message::User("核对 Q3 税务报表折旧".into())),
                json!({"channel": "desktop"}),
            )
            .await
            .unwrap();
        store
            .append(
                "owner",
                EntryKind::Message(Message::Assistant(AssistantMessage {
                    content: "已记录 Q3 税务报表折旧差异。".into(),
                    ..Default::default()
                })),
                json!({"channel": "desktop"}),
            )
            .await
            .unwrap();
    }
    // Seed a due background task owned by the >48h old topic #3 ("owner~t3").
    fs::write(
        temp.0.join("tasks.json"),
        serde_json::to_string_pretty(&json!({
            "next_id": 2,
            "tasks": [{
                "id": 1,
                "origin": DESKTOP_TAPE,
                "thread": "owner~t3",
                "prompt": "执行离线长任务",
                "created": old_ms as i64,
                "start": "now",
                "next": old_ms as i64,
                "every_minutes": null
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let model = Arc::new(DormantModel {
        task_started: task_started.clone(),
        task_release: task_release.clone(),
    });
    let saw_dormant_memory_revival = Arc::new(AtomicBool::new(false));
    let saw_active_task_immunity = Arc::new(AtomicBool::new(false));
    let revival_flag = saw_dormant_memory_revival.clone();
    let task_flag = saw_active_task_immunity.clone();
    let judge = RecordingJudge::new(move |req| {
        let input = judge_input(req);
        let body = judge_body(req);
        if input.contains("Q3 税务报表") && !input.contains("群里") {
            if req.system.contains("OLD, DORMANT") {
                assert!(
                    body.contains("MEMORY.md") && body.contains("Q3 税务报表在主账本"),
                    "dormant judge must see memory excerpts: {body}"
                );
                revival_flag.store(true, Ordering::SeqCst);
                if req.system.contains("numbered candidate") {
                    "1".into()
                } else {
                    "continue".into()
                }
            } else {
                // Stage 1 checks active topics only; reject so Stage 2 evaluates dormant topic #1 with memory!
                "new".into()
            }
        } else if input.contains("那个长任务进度") {
            // Active-work immunity: >48h old topic #3 with running task must be treated as ACTIVE, NOT dormant!
            assert!(
                body.contains("Running background task:"),
                "active work immunity must show running background task: {body}"
            );
            assert!(
                !req.system.contains("OLD, DORMANT"),
                "topic with running background task must not be dormant: {}",
                req.system
            );
            task_flag.store(true, Ordering::SeqCst);
            // Pick the candidate block that mentions the running background task.
            if req.system.contains("numbered candidate") {
                for section in body.split("Candidate ").skip(1) {
                    if let Some((num, rest)) = section.split_once('\n')
                        && rest.contains("Running background task:")
                    {
                        return num.trim().to_owned();
                    }
                }
                panic!("running background task candidate not found in: {body}");
            } else {
                "continue".into()
            }
        } else {
            "new".into()
        }
    });

    let mut h = Harness::start(
        &temp,
        model,
        judge.clone(),
        single_owner_policy(USER),
        false,
    )
    .await;
    // Wait until background task #1 on >48h old topic #3 is actively running.
    time::timeout(TIMEOUT, task_started.notified())
        .await
        .unwrap();

    // 1. Vague message without evidence -> does NOT blindly revive old dormant topic #1 -> starts fresh topic #4!
    h.desktop_send("vague", "帮我看看今天有什么安排").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "vague")
        .await;
    let route_vague = h
        .server
        .app
        .topics
        .lookup_routed_message_in(OWNER_SPACE, DESKTOP_TAPE, "vague")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        route_vague.topic_id, 4,
        "vague message must start fresh topic"
    );

    // 2. Concrete evidence message -> Stage 1 skips active topics, Stage 2 supplies MEMORY.md and revives dormant topic #1!
    h.desktop_send("tax", "接着处理 Q3 税务报表折旧核对").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "tax")
        .await;
    let route_tax = h
        .server
        .app
        .topics
        .lookup_routed_message_in(OWNER_SPACE, DESKTOP_TAPE, "tax")
        .await
        .unwrap()
        .unwrap();
    assert!(
        saw_dormant_memory_revival.load(Ordering::SeqCst),
        "dormant revival judge must be invoked with MEMORY.md excerpts"
    );
    assert_eq!(
        route_tax.topic_id, 1,
        "concrete evidence must revive dormant topic #1"
    );

    // 3. Active-work immunity: >48h old topic #3 has running background task #1 -> stays ACTIVE (not dormant) and routes to #3!
    h.desktop_send("bg_check", "那个长任务进度怎么样？").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "bg_check")
        .await;
    let route_bg = h
        .server
        .app
        .topics
        .lookup_routed_message_in(OWNER_SPACE, DESKTOP_TAPE, "bg_check")
        .await
        .unwrap()
        .unwrap();
    assert!(
        saw_active_task_immunity.load(Ordering::SeqCst),
        "judge must see running background task on >48h old topic without OLD, DORMANT"
    );
    assert_eq!(
        route_bg.topic_id, 3,
        "running background task must keep >48h old topic #3 active"
    );
    task_release.notify_one();
    h.find(|f| f["event"] == "message" && f["kind"] == "task" && f["task"] == 1)
        .await;

    // 4. Isolated non-owner Telegram group chat must NEVER receive owner MEMORY.md excerpts,
    //    even when its own dormant topic has matching anchors and invokes the dormant judge!
    let group_id = -100998877i64;
    let group_space = format!("telegram:{group_id}");
    let group_ledger = h.server.app.agent.tape(format!("{group_space}~topics"));
    group_ledger
        .event(
            "topic_open",
            json!({
                "topic": 1,
                "tape": group_space,
                "at": old_ms,
                "fallback_title": "Q3 税务报表群聊核对",
                "channel": group_space,
            }),
        )
        .await
        .unwrap();
    group_ledger
        .event(
            "topic_title",
            json!({
                "topic": 1,
                "title": "Q3 税务报表群聊核对",
            }),
        )
        .await
        .unwrap();
    h.server
        .app
        .agent
        .tape(group_space.as_str())
        .append(
            EntryKind::Message(Message::User("群里讨论 Q3 税务报表折旧".into())),
            json!({"channel": group_space}),
        )
        .await
        .unwrap();
    let req_before = judge.requests().len();
    h.tg_send_raw(group_id, USER, false, 777, "群里接着看 Q3 税务报表折旧")
        .await;
    h.wait_tg_sent_count(1).await;
    let group_reqs = &judge.requests()[req_before..];
    assert!(
        !group_reqs.is_empty(),
        "isolated group chat with matching dormant anchors must invoke dormant judge"
    );
    for req in group_reqs {
        assert!(
            !judge_body(req).contains("Q3 税务报表在主账本"),
            "isolated Telegram chat must NEVER read owner private memory!"
        );
    }

    h.close().await;
}

#[tokio::test]
async fn owner_identity_binding_isolation_policy_transitions_grants_and_message_id_collisions() {
    let temp = Temp::new();
    let model = Arc::new(ClosureModel(|req: &LlmRequest| {
        let last = req
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::User(t) => Some(t.as_str()),
                _ => None,
            })
            .unwrap_or("");
        Ok(LlmResponse {
            message: AssistantMessage {
                content: format!("收到：{last}"),
                ..Default::default()
            },
            ..Default::default()
        })
    }));
    let judge = RecordingJudge::new(|req| {
        if req.system.contains("numbered candidate") {
            "1".into()
        } else {
            "continue".into()
        }
    });

    let mut h = Harness::start(
        &temp,
        model.clone(),
        judge.clone(),
        single_owner_policy(USER),
        false,
    )
    .await;

    // 1. Initial Desktop + sole Telegram DM binds OWNER_SPACE to USER.
    // Deliberately use the SAME message_id ("42") on BOTH Desktop and Telegram to test collision safety!
    h.desktop_send("42", "桌面机密计划").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "42")
        .await;
    h.tg_send_raw(USER, USER, true, 42, "TG 同号 42 补充").await;
    let sent = h.wait_tg_sent_count(1).await;
    assert!(
        sent[0].body["text"]
            .as_str()
            .unwrap()
            .contains("TG 同号 42 补充"),
        "Telegram message_id 42 must NOT collide with Desktop message_id 42"
    );
    h.wait_all_idle().await;
    assert_eq!(
        h.server
            .app
            .owner_scope
            .bound_telegram_id(&h.server.app.topics)
            .await
            .unwrap(),
        Some(USER)
    );

    // Grant a temporary topic grant under active shared auth_scope ("owner:tg:USER").
    let auth_before = h
        .server
        .app
        .owner_scope
        .sync_auth_scope(&format!("telegram:{USER}"));
    assert_eq!(auth_before, format!("owner:tg:{USER}"));
    h.server.app.approvals.grant_topic_in_scope(
        "owner",
        &auth_before,
        crate::approvals::TopicScope::McpSite(crate::approvals::McpSiteTopicScope {
            server: "browser".into(),
            site: "example.com".into(),
        }),
    );
    assert!(h.server.app.approvals.has_mcp_site_grant_in_scope(
        "owner",
        &auth_before,
        "browser",
        "example.com"
    ));
    // Disconnecting an isolated Telegram group chat must NOT revoke owner:tg:USER grants!
    h.server
        .app
        .approvals
        .cancel_conversation("telegram:-100555");
    assert!(
        h.server.app.approvals.has_mcp_site_grant_in_scope(
            "owner",
            &auth_before,
            "browser",
            "example.com"
        ),
        "cancelling an isolated group chat must not wipe owner:tg:USER grants"
    );

    // 1b. New OWNER_SPACE topics opened from Telegram must allocate "owner*" tapes, NEVER "telegram:USER*"!
    h.tg_send_raw(USER, USER, true, 43, "在手机上起一个新话题测试磁带名")
        .await;
    h.wait_tg_sent_count(2).await;
    h.wait_all_idle().await;
    let owner_topics = h.server.app.topics.list(OWNER_SPACE, true).await.unwrap();
    assert!(
        owner_topics
            .iter()
            .all(|t| t.tape == OWNER_SPACE || t.tape.starts_with("owner~t")),
        "new OWNER_SPACE topics must never allocate telegram:* tapes: {:?}",
        owner_topics.iter().map(|t| &t.tape).collect::<Vec<_>>()
    );

    // 2. Disable Telegram -> Desktop still works on OWNER_SPACE, and shared Telegram grants are REVOKED!
    h.set_policy(TelegramPolicy::default()).await;
    assert!(
        !h.server.app.approvals.has_mcp_site_grant_in_scope(
            "owner",
            &auth_before,
            "browser",
            "example.com"
        ),
        "disabling Telegram must immediately revoke owner:tg:* topic grants"
    );
    let desktop_scope = h
        .server
        .app
        .owner_scope
        .resolve_desktop(&h.server.app.topics, h.store.as_ref())
        .await
        .unwrap();
    assert_eq!(desktop_scope.space, OWNER_SPACE);
    assert_eq!(desktop_scope.auth_scope, "owner:desktop");
    assert!(!desktop_scope.shared);

    // 3. Re-enable SAME sole user -> seamlessly re-shares OWNER_SPACE!
    h.set_policy(single_owner_policy(USER)).await;
    let reenabled = h
        .server
        .app
        .owner_scope
        .resolve_telegram(&h.server.app.topics, USER, USER, true)
        .await
        .unwrap();
    assert_eq!(reenabled.space, OWNER_SPACE);
    assert!(reenabled.shared);

    // 4. Change sole user to OTHER_USER -> strictly isolated on telegram:OTHER_USER, NEVER sees USER's chats!
    let other = USER + 10;
    h.set_policy(single_owner_policy(other)).await;
    let other_scope = h
        .server
        .app
        .owner_scope
        .resolve_telegram(&h.server.app.topics, other, other, true)
        .await
        .unwrap();
    assert_eq!(other_scope.space, format!("telegram:{other}"));
    assert_eq!(other_scope.auth_scope, format!("telegram:{other}"));
    assert!(!other_scope.shared);
    // Owner binding remains locked to original USER!
    assert_eq!(
        h.server
            .app
            .owner_scope
            .bound_telegram_id(&h.server.app.topics)
            .await
            .unwrap(),
        Some(USER)
    );

    // 5. Multi-user allowlist -> sole_allowed_user = None -> even original USER is isolated into
    // `telegram:{USER}~isolated` because legacy `telegram:{USER}` was imported into OWNER_SPACE!
    h.set_policy(TelegramPolicy {
        enabled: true,
        sole_allowed_user: None,
    })
    .await;
    let multi_scope = h
        .server
        .app
        .owner_scope
        .resolve_telegram(&h.server.app.topics, USER, USER, true)
        .await
        .unwrap();
    assert_eq!(multi_scope.space, format!("telegram:{USER}~isolated"));
    assert!(!multi_scope.shared);

    // 6. Group chat -> always isolated even when single owner is enabled!
    h.set_policy(single_owner_policy(USER)).await;
    let group_scope = h
        .server
        .app
        .owner_scope
        .resolve_telegram(&h.server.app.topics, -100555, USER, false)
        .await
        .unwrap();
    assert_eq!(group_scope.space, "telegram:-100555");
    assert!(!group_scope.shared);

    // 7. Restart persistence: close and reopen fresh server on same SQLite DB -> still rejects OTHER_USER!
    h.close().await;
    let h2 = Harness::start(&temp, model, judge, single_owner_policy(other), false).await;
    let persisted_other = h2
        .server
        .app
        .owner_scope
        .resolve_telegram(&h2.server.app.topics, other, other, true)
        .await
        .unwrap();
    assert_eq!(persisted_other.space, format!("telegram:{other}"));
    assert!(!persisted_other.shared);
    assert_eq!(
        h2.server
            .app
            .owner_scope
            .bound_telegram_id(&h2.server.app.topics)
            .await
            .unwrap(),
        Some(USER)
    );
    h2.close().await;
}

#[tokio::test]
async fn legacy_migration_is_readonly_and_desktop_history_filters_imported_telegram_entries() {
    let temp = Temp::new();
    let store = Arc::new(SqliteTapeStore::open(temp.0.join("transcripts.db")).unwrap());
    let now = 1_800_000_000_000u64;
    let tg_tape = format!("telegram:{USER}");

    // Seed pre-migration legacy desktop~topics + desktop tape AND legacy telegram:USER~topics + telegram:USER tape.
    store
        .append(
            "desktop~topics",
            EntryKind::Event {
                name: "topic_open".into(),
                data: json!({
                    "topic": 1, "tape": "desktop", "at": now - 20_000, "fallback_title": "桌面旧事"
                }),
            },
            Value::Null,
        )
        .await
        .unwrap();
    store
        .append(
            "desktop",
            EntryKind::Message(Message::User("桌面旧消息".into())),
            Value::Null,
        )
        .await
        .unwrap();
    store
        .append(
            "desktop",
            EntryKind::Message(Message::Assistant(AssistantMessage {
                content: "桌面旧回复".into(),
                ..Default::default()
            })),
            Value::Null,
        )
        .await
        .unwrap();

    store
        .append(
            &format!("{tg_tape}~topics"),
            EntryKind::Event {
                name: "topic_open".into(),
                data: json!({
                    "topic": 1, "tape": tg_tape, "at": now - 10_000, "fallback_title": "TG 旧事"
                }),
            },
            Value::Null,
        )
        .await
        .unwrap();
    store
        .append(
            &tg_tape,
            EntryKind::Message(Message::User("TG 旧消息".into())),
            Value::Null,
        )
        .await
        .unwrap();
    store
        .append(
            &tg_tape,
            EntryKind::Message(Message::Assistant(AssistantMessage {
                content: "TG 旧回复".into(),
                ..Default::default()
            })),
            Value::Null,
        )
        .await
        .unwrap();

    // Snapshot original legacy ledgers before migration!
    let legacy_desktop_ledger_before = store.read("desktop~topics").await.unwrap();
    let legacy_tg_ledger_before = store.read(&format!("{tg_tape}~topics")).await.unwrap();
    drop(store);

    let model = Arc::new(ClosureModel(|req: &LlmRequest| {
        // Verify Desktop continuation on imported legacy TG tape actually sees the legacy TG messages!
        assert!(
            req.messages
                .iter()
                .any(|m| matches!(m, Message::User(t) if t == "TG 旧消息")),
            "Desktop continuation must see imported legacy TG history in model context: {:?}",
            req.messages
        );
        Ok(LlmResponse {
            message: AssistantMessage {
                content: "桌面已接续 TG 旧事。".into(),
                ..Default::default()
            },
            ..Default::default()
        })
    }));
    // Route Desktop's message to candidate #1 (most recently active = imported TG 旧事!).
    let judge = RecordingJudge::new(|req| {
        if req.system.contains("numbered candidate") {
            "1".into()
        } else {
            "continue".into()
        }
    });

    let mut h = Harness::start(&temp, model, judge, single_owner_policy(USER), false).await;

    h.desktop_send("cont", "接着刚才手机上聊的").await;
    let done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "cont")
        .await;
    assert_eq!(done["text"], "桌面已接续 TG 旧事。");

    // Verify legacy ledgers were NEVER modified!
    assert_eq!(
        h.store.read("desktop~topics").await.unwrap(),
        legacy_desktop_ledger_before
    );
    assert_eq!(
        h.store.read(&format!("{tg_tape}~topics")).await.unwrap(),
        legacy_tg_ledger_before
    );

    // Verify reloaded Desktop history shows Desktop's legacy messages + Desktop's new continuation,
    // and NEVER dumps pre-migration Telegram bubbles onto Desktop!
    let history = h.desktop_history().await;
    let texts: Vec<&str> = history
        .iter()
        .filter_map(|item| item["text"].as_str())
        .collect();
    assert_eq!(
        texts,
        vec![
            "桌面旧消息",
            "桌面旧回复",
            "接着刚才手机上聊的",
            "桌面已接续 TG 旧事。",
        ]
    );

    h.close().await;
}

#[tokio::test]
async fn background_task_follows_relevant_followup_parks_when_offline_and_records_actual_channel() {
    let temp = Temp::new();
    let task2_gate = Arc::new(Notify::new());
    let task2_started = Arc::new(Notify::new());
    let t2_gate = task2_gate.clone();
    let t2_start = task2_started.clone();

    struct TaskModel {
        t2_gate: Arc<Notify>,
        t2_start: Arc<Notify>,
    }

    #[async_trait]
    impl Model for TaskModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let has_tool = request
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool(_)));
            let last = request
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .unwrap_or("");
            if last.contains("安排构建任务一") && !has_tool {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call("task_create", json!({"prompt": "跑构建一"}))],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("安排构建任务一") {
                let text = "已安排构建任务一。";
                on_delta(Delta::Text(text.into()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("跑构建一") {
                let text = "构建一成功";
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("安排离线回归任务二") && !has_tool {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call("task_create", json!({"prompt": "跑回归二"}))],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("安排离线回归任务二") {
                let text = "已安排离线回归任务二。";
                on_delta(Delta::Text(text.into()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("跑回归二") {
                self.t2_start.notify_one();
                self.t2_gate.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "回归二完成".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            let text = "收到。";
            on_delta(Delta::Text(text.into()));
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: text.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model = Arc::new(TaskModel { t2_gate, t2_start });
    let judge = RecordingJudge::new(|req| {
        let input = judge_input(req);
        if input.contains("回归二进度") {
            // Find candidate index for the topic whose excerpt mentions 离线回归任务二
            let body = judge_body(req);
            if body.contains("Candidate ") {
                for section in body.split("Candidate ").skip(1) {
                    if let Some((num, rest)) = section.split_once('\n')
                        && rest.contains("离线回归任务二")
                    {
                        return num.trim().to_owned();
                    }
                }
            }
            "continue".into()
        } else {
            "new".into()
        }
    });

    let mut h = Harness::start(&temp, model, judge, single_owner_policy(USER), false).await;

    // --- Subtest A: Unrelated Telegram chat must NOT redirect Desktop task #1 ---
    h.tg_send_dm(USER, "无关闲聊：午饭吃什么").await;
    h.wait_tg_sent_count(1).await;
    h.wait_all_idle().await;

    h.desktop_send("t1", "安排构建任务一").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "t1")
        .await;
    let task1_msg = h
        .find(|f| f["event"] == "message" && f["kind"] == "task" && f["task"] == 1)
        .await;
    assert_eq!(task1_msg["text"], "[Task #1] 构建一成功");
    assert_eq!(
        h.tg_sent_messages().len(),
        1,
        "Task #1 must NOT go to Telegram"
    );

    // --- Subtest B: Relevant Telegram follow-up redirects task #2 -> Telegram offline parks it (NO silent fallback!)
    //     -> Relevant Desktop follow-up redirects & delivers to Desktop -> records actual channel! ---
    h.desktop_send("t2", "安排离线回归任务二").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "t2")
        .await;
    time::timeout(TIMEOUT, task2_started.notified())
        .await
        .unwrap();

    // Owner follows up on THIS work from Telegram!
    h.tg_send_dm(USER, "回归二进度怎么样？").await;
    h.wait_tg_sent_count(2).await;
    h.wait_all_idle().await;

    // Now Telegram goes OFFLINE (transport fails AND detached) before Task #2 completes!
    h.tg_online.store(false, Ordering::SeqCst);
    h.owners.set_telegram(None);
    task2_gate.notify_one();

    // Wait for task_reply to be recorded on cortana:task:2.
    time::timeout(TIMEOUT, async {
        loop {
            let entries = h.store.read("cortana:task:2").await.unwrap();
            if entries
                .iter()
                .any(|e| matches!(&e.kind, EntryKind::Event { name, .. } if name == "task_reply"))
            {
                break;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // Give scheduler a moment — it must PARK without silently falling back to Desktop!
    time::sleep(Duration::from_millis(120)).await;
    let task2_entries = h.store.read("cortana:task:2").await.unwrap();
    assert!(
        !task2_entries.iter().any(|e| {
            matches!(&e.kind, EntryKind::Event { name, .. } if name == "task_delivered")
        }),
        "offline Telegram task must park, never silently fall back to Desktop!"
    );
    // Reloaded Desktop history must NOT show the undelivered parked task reply!
    let hist_parked = h.desktop_history().await;
    assert!(
        !hist_parked.iter().any(|item| item["task"] == 2),
        "Desktop history must hide undelivered parked task reply"
    );

    // Subtest C check (blocked destination on policy change):
    let t2_topic = h
        .server
        .app
        .topics
        .list(OWNER_SPACE, true)
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.last_owner_channel.as_deref() == Some(format!("telegram:{USER}").as_str()))
        .expect("topic targeted at telegram");
    h.set_policy(single_owner_policy(USER + 10)).await;
    let blocked = h
        .server
        .app
        .owner_scope
        .resolve_task_destination(&h.server.app.topics, DESKTOP_TAPE, &t2_topic.tape)
        .await
        .unwrap();
    assert_eq!(blocked, BLOCKED_OWNER_DESTINATION);
    // Restore policy so Desktop follow-up proceeds cleanly.
    h.set_policy(single_owner_policy(USER)).await;

    // Now owner follows up on Task #2's work from Desktop -> last_owner_channel flips to "desktop"
    // and hub triggers live.reconcile() -> Task #2 delivers to Desktop immediately!
    h.desktop_send("t2_desk", "在桌面看下回归二进度").await;
    let task2_msg = h
        .find(|f| f["event"] == "message" && f["kind"] == "task" && f["task"] == 2)
        .await;
    assert_eq!(task2_msg["text"], "[Task #2] 回归二完成");
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "t2_desk")
        .await;

    // Verify cortana:task:2 recorded the ACTUAL delivered channel ("desktop")!
    let delivered = h
        .store
        .read("cortana:task:2")
        .await
        .unwrap()
        .into_iter()
        .find(|e| matches!(&e.kind, EntryKind::Event { name, .. } if name == "task_delivered"))
        .expect("task_delivered event");
    assert_eq!(delivered.meta["channel"], DESKTOP_TAPE);

    // Reloaded Desktop history now shows Task #2 matching live Desktop UI!
    let hist_after = h.desktop_history().await;
    assert!(
        hist_after
            .iter()
            .any(|item| item["task"] == 2 && item["text"] == "[Task #2] 回归二完成")
    );

    h.close().await;
}

#[tokio::test]
async fn send_file_real_execution_mid_turn_switch_and_revocation() {
    let temp = Temp::new();
    let sample = temp.0.join("home/report.txt");
    fs::create_dir_all(sample.parent().unwrap()).unwrap();
    fs::write(&sample, "real report body").unwrap();
    let sample_path = sample.display().to_string();

    // Part 1: Real send_file execution on authorized Telegram DM succeeds & uploads to BotApi,
    // and mid-turn switch to Desktop drops send_file from subsequent steps.
    let step1_entered = Arc::new(Notify::new());
    let step1_release = Arc::new(Notify::new());
    let saw_send_file_on_tg = Arc::new(AtomicBool::new(false));
    let saw_send_file_after_desktop_switch = Arc::new(AtomicBool::new(false));
    let revoke_entered = Arc::new(Notify::new());
    let revoke_release = Arc::new(Notify::new());
    let saw_revoked_tool_error = Arc::new(AtomicBool::new(false));

    struct SendFileModel {
        sample_path: String,
        step1_entered: Arc<Notify>,
        step1_release: Arc<Notify>,
        saw_tg: Arc<AtomicBool>,
        saw_desk: Arc<AtomicBool>,
        revoke_entered: Arc<Notify>,
        revoke_release: Arc<Notify>,
        saw_revoked_err: Arc<AtomicBool>,
    }

    #[async_trait]
    impl Model for SendFileModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let has_send_file = request.tools.iter().any(|t| t.name == "send_file");
            let last_user = request
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .unwrap_or("");
            let tool_results: Vec<&str> = request
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Tool(r) => Some(r.content.as_str()),
                    _ => None,
                })
                .collect();

            if last_user.contains("发个真实文件") {
                if tool_results.is_empty() {
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            tool_calls: vec![call(
                                "send_file",
                                json!({"path": self.sample_path, "as_document": true}),
                            )],
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                let text = format!("文件已发送: {}", tool_results.last().unwrap());
                on_delta(Delta::Text(text.clone()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text,
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }

            if last_user.contains("在途撤销测试") {
                if tool_results.is_empty() {
                    self.revoke_entered.notify_one();
                    self.revoke_release.notified().await;
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            tool_calls: vec![call(
                                "send_file",
                                json!({"path": self.sample_path, "as_document": true}),
                            )],
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                if tool_results
                    .iter()
                    .any(|r| r.contains("no longer authorized"))
                {
                    self.saw_revoked_err.store(true, Ordering::SeqCst);
                }
                let text = "撤销后已拦截发送。";
                on_delta(Delta::Text(text.into()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }

            if tool_results.is_empty() {
                self.saw_tg.store(has_send_file, Ordering::SeqCst);
                self.step1_entered.notify_one();
                self.step1_release.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call("missing_offline_tool", json!({}))],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            self.saw_desk.store(has_send_file, Ordering::SeqCst);
            let text = "已切换到桌面，不再提供 Telegram 文件发送。";
            on_delta(Delta::Text(text.into()));
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: text.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model = Arc::new(SendFileModel {
        sample_path,
        step1_entered: step1_entered.clone(),
        step1_release: step1_release.clone(),
        saw_tg: saw_send_file_on_tg.clone(),
        saw_desk: saw_send_file_after_desktop_switch.clone(),
        revoke_entered: revoke_entered.clone(),
        revoke_release: revoke_release.clone(),
        saw_revoked_err: saw_revoked_tool_error.clone(),
    });
    let judge = RecordingJudge::new(|req| {
        let input = judge_input(req);
        if input.contains("不用发手机了") {
            if req.system.contains("numbered candidate") {
                "1".into()
            } else {
                "continue".into()
            }
        } else {
            "new".into()
        }
    });

    let mut h = Harness::start_with_mode(
        &temp,
        model,
        judge,
        single_owner_policy(USER),
        false,
        ApprovalMode::Auto,
    )
    .await;

    // 1. Authorized Telegram DM turn executes send_file end-to-end and uploads to BotApi!
    h.tg_send_dm(USER, "发个真实文件").await;
    let sent = h.wait_tg_sent_count(1).await;
    assert!(
        sent[0].body["text"]
            .as_str()
            .unwrap()
            .contains("Sent as document"),
        "expected successful send_file reply, got: {:?}",
        sent[0].body
    );
    assert_eq!(
        h.tg_api.records("sendDocument").len(),
        1,
        "BotApi must have received exactly 1 real sendDocument upload"
    );
    h.wait_all_idle().await;

    // 2. Active-turn revocation: Telegram turn in OWNER_SPACE has sharing revoked BEFORE calling
    //    send_file -> active turn MUST abort immediately with ZERO upload AND ZERO Telegram reply leak!
    h.tg_send_dm(USER, "在途撤销测试").await;
    time::timeout(TIMEOUT, revoke_entered.notified())
        .await
        .unwrap();
    h.set_policy(TelegramPolicy {
        enabled: true,
        sole_allowed_user: None,
    })
    .await;
    revoke_release.notify_one();
    h.wait_all_idle().await;
    assert!(
        !saw_revoked_tool_error.load(Ordering::SeqCst),
        "demoted OWNER_SPACE turn must abort at hook boundary before continuing another model step"
    );
    assert_eq!(
        h.tg_api.records("sendDocument").len(),
        1,
        "revoked active-turn send_file MUST NOT upload any document to BotApi"
    );
    assert_eq!(
        h.tg_api.records("sendMessage").len(),
        1,
        "demoted OWNER_SPACE turn MUST NOT send any post-demotion text reply to Telegram"
    );

    // 3. Re-enable single owner and verify mid-turn switch Telegram -> Desktop drops send_file!
    h.set_policy(single_owner_policy(USER)).await;
    h.tg_send_dm(USER, "把报告发给我").await;
    time::timeout(TIMEOUT, step1_entered.notified())
        .await
        .unwrap();
    h.desktop_send("d_takeover", "不用发手机了，直接在桌面告诉我")
        .await;
    step1_release.notify_one();
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_takeover")
        .await;

    assert!(
        saw_send_file_on_tg.load(Ordering::SeqCst),
        "send_file should be offered while active origin is Telegram"
    );
    assert!(
        !saw_send_file_after_desktop_switch.load(Ordering::SeqCst),
        "send_file MUST NOT be offered after mid-turn switch to Desktop"
    );

    h.close().await;
}

#[tokio::test]
async fn ambiguity_clarification_natural_prompt_attachments_restart_cross_channel_cancel_and_unrelated()
 {
    let temp = Temp::new();
    let model = Arc::new(ClosureModel(|req: &LlmRequest| {
        let last = req
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::User(t) => Some(t.as_str()),
                _ => None,
            })
            .unwrap_or("");
        let has_image = req
            .messages
            .iter()
            .any(|m| matches!(m, Message::User(t) if t.contains("shot.png")));
        let reply = if last.contains("就改第一个") || last.contains("按第 1 个") {
            assert!(
                has_image,
                "clarified turn must preserve original attachment: {:?}",
                req.messages
            );
            "已结合附图完成第一个事项的调整。"
        } else if last.contains("查一下明天天气") {
            "明天晴，22度。"
        } else {
            "已记录。"
        };
        Ok(LlmResponse {
            message: AssistantMessage {
                content: reply.into(),
                ..Default::default()
            },
            ..Default::default()
        })
    }));
    let judge = RecordingJudge::new(|req| {
        let input = judge_input(req);
        if req.system.contains("previously asked the owner to clarify") {
            if input.contains("第一个") || input.contains("第 1 个") {
                "1".into()
            } else if input.contains("明天天气") {
                "unrelated".into()
            } else {
                "neither".into()
            }
        } else if input.contains("帮我改一下这个") || input.contains("再帮我看下") {
            "ambiguous 1,2".into()
        } else {
            "new".into()
        }
    });

    let mut h = Harness::start(
        &temp,
        model.clone(),
        judge.clone(),
        single_owner_policy(USER),
        false,
    )
    .await;

    // Seed two distinct recent threads so ambiguity is plausible.
    h.desktop_send("t_deploy", "先看服务部署配置").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "t_deploy")
        .await;
    h.desktop_send("t_invoice", "再核对一下发票金额").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "t_invoice")
        .await;
    h.wait_all_idle().await;

    // --- Subtest A: Desktop opens clarification with attachment -> Restart -> Cross-channel Telegram answer! ---
    h.desktop_send_with_png("amb1", "帮我改一下这个").await;
    let clar_finish = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "amb1")
        .await;
    let clar_prompt = clar_finish["text"].as_str().unwrap().to_owned();
    assert_no_topic_jargon(&clar_prompt, "clarification prompt");
    assert!(
        clar_prompt.contains("1.") && clar_prompt.contains("2."),
        "clarification should list candidates naturally: {clar_prompt}"
    );

    // RESTART server before answering!
    h.close().await;
    let mut h = Harness::start(
        &temp,
        model.clone(),
        judge.clone(),
        single_owner_policy(USER),
        false,
    )
    .await;

    // Verify Desktop history after restart shows the original message (with attachment!) AND the clarification question!
    let hist_after_restart = h.desktop_history().await;
    let amb_owner = hist_after_restart
        .iter()
        .find(|i| i["role"] == "owner" && i["text"] == "帮我改一下这个")
        .expect("original ambiguous message in history");
    assert_eq!(amb_owner["attachments"].as_array().unwrap().len(), 1);
    assert!(
        hist_after_restart
            .iter()
            .any(|i| i["role"] == "cortana" && i["text"] == clar_prompt)
    );
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_some(),
        "pending clarification must survive restart"
    );

    // Cross-channel answer from Telegram resolves the persisted clarification with original attachment!
    h.tg_send_dm(USER, "就改第一个").await;
    let sent = h.wait_tg_sent_count(1).await;
    assert!(
        sent[0].body["text"]
            .as_str()
            .unwrap()
            .contains("已结合附图完成第一个事项的调整")
    );
    h.wait_all_idle().await;
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_none()
    );
    // Original message ID ("amb1") MUST be recorded in ledger.routed so a retry does NOT re-execute!
    assert!(
        h.server
            .app
            .topics
            .lookup_routed_message_in(OWNER_SPACE, DESKTOP_TAPE, "amb1")
            .await
            .unwrap()
            .is_some(),
        "original clarification message_id must be persisted in routed for deduplication"
    );

    // --- Subtest B: Desktop opens clarification with attachment -> Desktop answers -> Live vs Reloaded parity! ---
    h.desktop_send_with_png("amb2", "帮我改一下这个").await;
    let clar2 = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "amb2")
        .await;
    let clar2_text = clar2["text"].as_str().unwrap().to_owned();
    assert_no_topic_jargon(&clar2_text, "clarification 2");

    h.desktop_send("ans2", "按第 1 个来").await;
    let ans2_done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "ans2")
        .await;
    assert_eq!(ans2_done["text"], "已结合附图完成第一个事项的调整。");
    h.wait_all_idle().await;

    // Reloaded Desktop history must show ans2 with ONLY its own text ("按第 1 个来") and NO duplicated attachment!
    let hist2 = h.desktop_history().await;
    let ans2_item = hist2
        .iter()
        .find(|i| i["role"] == "owner" && i["text"] == "按第 1 个来")
        .expect("clarification answer bubble in history");
    assert!(
        ans2_item.get("attachments").is_none(),
        "clarification answer bubble must not duplicate original message's attachment: {ans2_item}"
    );
    // And all item IDs must be strictly unique (Desktop renderer keys by id!).
    let ids: HashSet<u64> = hist2.iter().map(|i| i["id"].as_u64().unwrap()).collect();
    assert_eq!(ids.len(), hist2.len(), "history item IDs must be unique");

    // --- Subtest C: Cancel via cancel phrase ("算了") AND via /stop ---
    h.desktop_send("amb3", "再帮我看下").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "amb3")
        .await;
    h.desktop_send("cancel3", "算了").await;
    let cancel3 = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "cancel3")
        .await;
    assert_no_topic_jargon(cancel3["text"].as_str().unwrap(), "cancel reply");
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_none()
    );
    let hist3 = h.desktop_history().await;
    assert!(
        hist3
            .iter()
            .any(|i| i["role"] == "owner" && i["text"] == "算了")
    );
    assert!(
        hist3
            .iter()
            .any(|i| i["role"] == "cortana" && i["text"] == cancel3["text"])
    );

    // Cancel via Desktop `stop` RPC!
    h.desktop_send("amb4", "再帮我看下").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "amb4")
        .await;
    let stop_res = h.result("stop", None).await;
    assert_eq!(stop_res["stopped"], json!(["clarification"]));
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_none()
    );

    // Isolated group chat `/stop` MUST NOT clear OWNER_SPACE's pending clarification!
    h.desktop_send("amb5", "再帮我看下").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "amb5")
        .await;
    let group_stop = h.tg_send_raw(-100777, USER, false, 999, "/stop").await;
    assert_eq!(group_stop.as_deref(), Some("当前没有在进行的回复。"));
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_some(),
        "isolated Telegram group /stop must never clear OWNER_SPACE pending clarification"
    );

    // Owner DM `/stop` DOES clear OWNER_SPACE's pending clarification!
    let (_, stop_reply) = h.tg_send_dm(USER, "/stop").await;
    assert_eq!(stop_reply.as_deref(), Some("已停止当前回复。"));
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_none()
    );

    // --- Subtest D: Unrelated new request MUST clear pending clarification so subsequent
    //     "算了" / "1" are NOT hijacked by the dismissed clarification! ---
    h.desktop_send("amb6", "再帮我看下").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "amb6")
        .await;
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_some()
    );
    h.desktop_send("unrel6", "查一下明天天气").await;
    let unrel6 = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "unrel6")
        .await;
    assert_eq!(unrel6["text"], "明天晴，22度。");
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_none(),
        "unrelated new request must immediately dismiss pending clarification"
    );
    // Sending "算了" next MUST go to the normal model ("已记录。") instead of being hijacked!
    h.desktop_send("after_unrel", "算了").await;
    let after_unrel = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "after_unrel")
        .await;
    assert_eq!(
        after_unrel["text"], "已记录。",
        "subsequent '算了' after unrelated message must NOT be hijacked by old clarification"
    );

    // --- Subtest E: Quoting an OLD cleared Telegram clarification message ID while a DIFFERENT
    //     new clarification is active MUST NOT match as quoting the active clarification! ---
    // Trigger clarification #7 on Telegram so we capture its sent bot message ID.
    let sent_before_old_clar = h.tg_sent_messages().len();
    h.tg_send_dm(USER, "再帮我看下").await;
    let sent_after_old = h.wait_tg_sent_count(sent_before_old_clar + 1).await;
    let old_clar_msg_id = 500 + sent_after_old.len() as i64 - 1;
    // Cancel clarification #7.
    let (_, cancel_old) = h.tg_send_dm(USER, "/stop").await;
    assert_eq!(cancel_old.as_deref(), Some("已停止当前回复。"));
    // Trigger a NEW clarification #8 on Desktop.
    h.desktop_send("amb8", "再帮我看下").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "amb8")
        .await;
    // Reply on Telegram quoting OLD clarification #7's message ID with an unrelated message ->
    // must NOT be treated as `quoted_clarification == true` for clarification #8!
    let judge_before_old_quote = judge.requests().len();
    h.tg_send_reply(
        USER,
        USER,
        true,
        901,
        "查一下明天天气",
        Some(Quoted {
            message_id: old_clar_msg_id,
            text: Some("old clar".into()),
            from_bot: true,
        }),
    )
    .await;
    h.wait_tg_sent_count(sent_before_old_clar + 2).await;
    let new_judge_reqs = &judge.requests()[judge_before_old_quote..];
    let clar_req = new_judge_reqs
        .iter()
        .find(|r| r.system.contains("previously asked the owner to clarify"))
        .expect("clarification judge request");
    assert!(
        !judge_input(clar_req).contains("directly replied to your clarification message"),
        "quoting an old cleared clarification ID must NOT set quoted_clarification for a newer clarification"
    );

    h.close().await;
}

#[tokio::test]
async fn concurrent_identical_message_ids_across_desktop_and_telegram_do_not_collide() {
    let temp = Temp::new();
    let d_entered = Arc::new(Notify::new());
    let d_release = Arc::new(Notify::new());
    let tg_done = Arc::new(Notify::new());

    struct ConcurrentIdModel {
        d_entered: Arc<Notify>,
        d_release: Arc<Notify>,
        tg_done: Arc<Notify>,
    }

    #[async_trait]
    impl Model for ConcurrentIdModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            _on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let last = request
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .unwrap_or("");
            if last.contains("桌面并发 100") {
                self.d_entered.notify_one();
                self.d_release.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "桌面 100 完成".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            self.tg_done.notify_one();
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: "TG 100 完成".into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model = Arc::new(ConcurrentIdModel {
        d_entered: d_entered.clone(),
        d_release: d_release.clone(),
        tg_done: tg_done.clone(),
    });
    let judge = RecordingJudge::new(|_| "new".into());
    let mut h = Harness::start(&temp, model, judge, single_owner_policy(USER), false).await;

    // Desktop starts in-flight turn with id "100".
    h.desktop_send("100", "桌面并发 100").await;
    time::timeout(TIMEOUT, d_entered.notified()).await.unwrap();

    // While Desktop turn "100" is still running in OWNER_SPACE, Telegram sends message_id 100 concurrently!
    h.tg_send_raw(USER, USER, true, 100, "TG 并发 100").await;
    time::timeout(TIMEOUT, tg_done.notified()).await.unwrap();
    let sent = h.wait_tg_sent_count(1).await;
    assert_eq!(sent[0].body["text"], "TG 100 完成");

    // Release Desktop turn "100" and verify it also completes cleanly!
    d_release.notify_one();
    let d_done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "100")
        .await;
    assert_eq!(d_done["text"], "桌面 100 完成");

    h.close().await;
}

#[tokio::test]
async fn dormant_topic_with_pending_approval_or_running_task_stays_active_and_open_card_stays_safe()
{
    let temp = Temp::new();
    let model = Arc::new(ClosureModel(|req: &LlmRequest| {
        let has_tool = req.messages.iter().any(|m| matches!(m, Message::Tool(_)));
        let last = req
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::User(t) => Some(t.as_str()),
                _ => None,
            })
            .unwrap_or("");
        if last.contains("执行危险清理") && !has_tool {
            return Ok(LlmResponse {
                message: AssistantMessage {
                    tool_calls: vec![call("shell", json!({"command": "printf 'cleaned'"}))],
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        if last.contains("执行危险清理") {
            return Ok(LlmResponse {
                message: AssistantMessage {
                    content: "清理已完成。".into(),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        Ok(LlmResponse {
            message: AssistantMessage {
                content: "收到。".into(),
                ..Default::default()
            },
            ..Default::default()
        })
    }));
    let judge = RecordingJudge::new(|req| {
        let input = judge_input(req);
        if input.contains("老线程里的审批") {
            let body = judge_body(req);
            assert!(
                body.contains("Pending owner approvals: 1"),
                "old topic with open approval card must expose Pending owner approvals to router: {body}"
            );
            assert!(
                !req.system.contains("OLD, DORMANT"),
                "topic with pending approval must NOT be treated as dormant: {}",
                req.system
            );
            if req.system.contains("numbered candidate") {
                "1".into()
            } else {
                "continue".into()
            }
        } else {
            "new".into()
        }
    });

    let mut h = Harness::start(&temp, model, judge.clone(), single_owner_policy(USER), true).await;

    // Seed an old (>48h) topic #1 in OWNER_SPACE so by age alone it WOULD be dormant.
    let old_ms = 1_700_000_000_000u64;
    let ledger = h.server.app.agent.tape(OWNER_LEDGER);
    ledger
        .event("owner_bind", json!({"telegram_user_id": USER}))
        .await
        .unwrap();
    ledger
        .event(
            "topic_open",
            json!({
                "topic": 1,
                "tape": "owner",
                "at": old_ms,
                "fallback_title": "旧清理任务",
                "channel": "desktop",
            }),
        )
        .await
        .unwrap();

    // Verify age-old (>48h) topic #1 with a pending approval stays ACTIVE (not dormant) during routing!
    {
        let _blocking_guard = h.server.app.approvals.enter_blocking_thread("owner");
        h.desktop_send("old_appr_check", "查一下老线程里的审批")
            .await;
        h.find(|f| f["event"] == "turn_finished" && f["turn"] == "old_appr_check")
            .await;
        let routed = h
            .server
            .app
            .topics
            .lookup_routed_message_in(OWNER_SPACE, DESKTOP_TAPE, "old_appr_check")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            routed.topic_id, 1,
            "pending approval must keep >48h old topic #1 active instead of dormant"
        );
    }

    // Open a real shell approval card on Desktop (routes to a new topic #2).
    h.desktop_send("appr1", "执行危险清理").await;
    let prompt = h.find(|f| f["event"] == "prompt").await;
    let prompt_id = prompt["prompt_id"].as_str().unwrap().to_owned();
    assert_no_topic_jargon(prompt["html"].as_str().unwrap(), "approval card");

    // While the Desktop approval card is open, send an unrelated message from Telegram.
    // The approval card MUST stay open on Desktop (never migrated/cancelled by unrelated Telegram chat)!
    h.tg_send_dm(USER, "顺手问一句别的事情").await;
    h.wait_tg_sent_count(1).await;
    let open_prompts = h.result("prompts", None).await;
    assert_eq!(
        open_prompts["prompts"].as_array().unwrap().len(),
        1,
        "Desktop approval card must remain safely open on Desktop"
    );

    // Also verify age-old topic #2 if its timestamp were >48h old: open approval card keeps it active!
    // Force topic #2's last_active_at back in time via a synthetic old touch check on pending_threads:
    assert!(
        !h.server.app.approvals.pending_threads().is_empty(),
        "pending_threads must report the open approval card"
    );

    // Answer the open approval card on Desktop -> resumes cleanly and delivers result on Desktop!
    h.result(
        "answer",
        Some(json!({"prompt_id": prompt_id, "button": "allow"})),
    )
    .await;
    let done = h
        .find(|f| {
            f["event"] == "turn_finished"
                && f["text"].as_str().is_some_and(|t| t.contains("清理已完成"))
        })
        .await;
    assert_eq!(done["text"], "清理已完成。");
    h.wait_all_idle().await;

    // Reloaded Desktop history matches live Desktop UI (shows Desktop turn + resumed approval result, NOT Telegram's unrelated message).
    let history = h.desktop_history().await;
    assert!(
        history
            .iter()
            .any(|i| i["role"] == "owner" && i["text"] == "执行危险清理")
    );
    assert!(
        history
            .iter()
            .any(|i| i["role"] == "cortana" && i["text"] == "清理已完成。")
    );
    assert!(
        !history
            .iter()
            .any(|i| i["text"].as_str().is_some_and(|t| t.contains("顺手问一句")))
    );

    h.close().await;
}

#[tokio::test]
async fn cross_space_stop_cannot_cancel_owner_runs_or_approvals_while_owner_can_stop_cross_channel()
{
    let temp = Temp::new();
    let owner_entered = Arc::new(Notify::new());
    let owner_release = Arc::new(Notify::new());
    let owner_stop_entered = Arc::new(Notify::new());
    let owner_stop_release = Arc::new(Notify::new());

    struct StopIsolationModel {
        owner_entered: Arc<Notify>,
        owner_release: Arc<Notify>,
        owner_stop_entered: Arc<Notify>,
        owner_stop_release: Arc<Notify>,
    }

    #[async_trait]
    impl Model for StopIsolationModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let last = request
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .unwrap_or("");
            let has_tool = request
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool(_)));
            if last.contains("主人带审批长任务") {
                if !has_tool {
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            tool_calls: vec![call(
                                "shell",
                                json!({"command": "printf ok > stop_iso_marker; printf 'ok'"}),
                            )],
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                self.owner_entered.notify_one();
                self.owner_release.notified().await;
                let text = "主人任务未被隔离空间打断，已顺利完成。";
                on_delta(Delta::Text(text.into()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("主人可跨渠道停止的长任务") {
                self.owner_stop_entered.notify_one();
                self.owner_stop_release.notified().await;
                let text = "不应走到这里";
                on_delta(Delta::Text(text.into()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            let text = if last.contains("审批更新") || last.contains("[Approval update") {
                "主人审批后续也顺利完成。"
            } else {
                "收到。"
            };
            on_delta(Delta::Text(text.into()));
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: text.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model = Arc::new(StopIsolationModel {
        owner_entered: owner_entered.clone(),
        owner_release: owner_release.clone(),
        owner_stop_entered: owner_stop_entered.clone(),
        owner_stop_release: owner_stop_release.clone(),
    });
    let judge = RecordingJudge::new(|req| {
        if req.system.contains("numbered candidate") {
            "1".into()
        } else {
            "continue".into()
        }
    });

    let mut h = Harness::start_with_mode(
        &temp,
        model,
        judge,
        single_owner_policy(USER),
        true,
        ApprovalMode::Auto,
    )
    .await;

    // 1. Owner starts topic #1 on Desktop with a real ApprovalMode::Auto deferred shell card AND
    //    stays in-flight waiting on `owner_release`.
    h.desktop_send("owner_t1", "主人带审批长任务").await;
    let prompt = h.find(|f| f["event"] == "prompt").await;
    let prompt_id = prompt["prompt_id"].as_str().unwrap().to_owned();
    time::timeout(TIMEOUT, owner_entered.notified())
        .await
        .unwrap();

    // 2. Isolated Telegram group (-100777) AND isolated non-owner DM (200000002) BOTH create
    //    their own local topic #1 (identical numeric topic ID = 1!).
    let group_chat = -100777i64;
    let other_user = USER + 99;
    h.tg_client
        .set_allowed_users(HashSet::from([USER, other_user]));
    h.tg_send_raw(group_chat, USER, false, 3001, "群聊一号话题")
        .await;
    h.tg_send_raw(other_user, other_user, true, 4001, "陌生私聊一号话题")
        .await;
    h.wait_tg_sent_count(2).await;

    // 3. Isolated group sends BOTH quoted `/stop` (targeting its local topic #1) AND unquoted `/stop`.
    let group_q_stop = h
        .tg_send_reply(
            group_chat,
            USER,
            false,
            3002,
            "/stop",
            Some(Quoted {
                message_id: 3001,
                text: Some("群聊一号话题".into()),
                from_bot: false,
            }),
        )
        .await;
    assert_eq!(group_q_stop.as_deref(), Some("这条消息已经处理完了。"));
    let group_u_stop = h.tg_send_raw(group_chat, USER, false, 3003, "/stop").await;
    assert_eq!(group_u_stop.as_deref(), Some("当前没有在进行的回复。"));

    // 4. Isolated non-owner DM sends BOTH quoted `/stop` (targeting its local topic #1) AND unquoted `/stop`.
    let other_q_stop = h
        .tg_send_reply(
            other_user,
            other_user,
            true,
            4002,
            "/stop",
            Some(Quoted {
                message_id: 4001,
                text: Some("陌生私聊一号话题".into()),
                from_bot: false,
            }),
        )
        .await;
    assert_eq!(other_q_stop.as_deref(), Some("这条消息已经处理完了。"));
    let other_u_stop = h
        .tg_send_raw(other_user, other_user, true, 4003, "/stop")
        .await;
    assert_eq!(other_u_stop.as_deref(), Some("当前没有在进行的回复。"));

    // 5. Verify owner's Desktop deferred approval card is STILL open AND owner's turn finishes intact!
    let open_prompts = h.result("prompts", None).await;
    assert_eq!(
        open_prompts["prompts"].as_array().unwrap().len(),
        1,
        "isolated /stop MUST NOT cancel OWNER_SPACE open deferred approval cards"
    );
    owner_release.notify_one();
    let owner_done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "owner_t1")
        .await;
    assert_eq!(owner_done["text"], "主人任务未被隔离空间打断，已顺利完成。");

    // Owner approves the surviving deferred card -> follow-up completes cleanly!
    h.result(
        "answer",
        Some(json!({"prompt_id": prompt_id, "button": "allow"})),
    )
    .await;
    h.find(|f| {
        f["event"] == "turn_finished"
            && f["text"]
                .as_str()
                .is_some_and(|t| t.contains("主人审批后续也顺利完成"))
    })
    .await;
    h.wait_all_idle().await;

    // 6. Positive check: authorized single-owner Telegram DM quoting an OWNER_SPACE topic #1
    //    message CAN still stop an in-flight Desktop turn on topic #1 cross-channel!
    h.tg_client.set_allowed_users(HashSet::from([USER]));
    let (owner_tg_msg, _) = h.tg_send_dm(USER, "在 Telegram 跟进一下主人一号事项").await;
    h.wait_tg_sent_count(3).await;
    h.wait_all_idle().await;

    h.desktop_send("owner_stop_me", "主人可跨渠道停止的长任务")
        .await;
    time::timeout(TIMEOUT, owner_stop_entered.notified())
        .await
        .unwrap();
    let owner_q_stop = h
        .tg_send_reply(
            USER,
            USER,
            true,
            5001,
            "/stop",
            Some(Quoted {
                message_id: owner_tg_msg,
                text: Some("在 Telegram 跟进一下主人一号事项".into()),
                from_bot: false,
            }),
        )
        .await;
    assert_eq!(
        owner_q_stop.as_deref(),
        Some("已停止当前回复。"),
        "authorized single-owner DM must be able to /stop their own OWNER_SPACE Desktop turn cross-channel"
    );
    let cancelled = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "owner_stop_me")
        .await;
    assert_eq!(cancelled["cancelled"], true);

    owner_stop_release.notify_one();
    h.close().await;
}

#[tokio::test]
async fn migrated_legacy_tape_deferred_approval_blocks_after_revoke_and_never_writes_legacy_ledger()
{
    let temp = Temp::new();
    let store = Arc::new(SqliteTapeStore::open(temp.0.join("transcripts.db")).unwrap());
    let now = 1_800_000_000_000u64;
    let tg_channel = format!("telegram:{USER}");
    let legacy_ledger = format!("{tg_channel}~topics");

    // Seed pre-migration legacy telegram:{USER}~topics + legacy tape `telegram:{USER}`.
    store
        .append(
            &legacy_ledger,
            EntryKind::Event {
                name: "topic_open".into(),
                data: json!({
                    "topic": 1,
                    "tape": tg_channel,
                    "at": now - 10_000,
                    "fallback_title": "迁移前旧工单",
                }),
            },
            Value::Null,
        )
        .await
        .unwrap();
    store
        .append(
            &tg_channel,
            EntryKind::Message(Message::User("旧工单记录".into())),
            json!({"run_id": "legacy-r1"}),
        )
        .await
        .unwrap();
    let legacy_ledger_len_before = store.read(&legacy_ledger).await.unwrap().len();
    drop(store);

    let model = Arc::new(ClosureModel(|req: &LlmRequest| {
        let last = req
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::User(t) => Some(t.as_str()),
                _ => None,
            })
            .unwrap_or("");
        let has_tool = req.messages.iter().any(|m| matches!(m, Message::Tool(_)));
        if last.contains("触发旧磁带延迟审批") && !has_tool {
            return Ok(LlmResponse {
                message: AssistantMessage {
                    tool_calls: vec![call(
                        "shell",
                        json!({"command": "printf legacy > leg_marker; printf 'legacy-ok'"}),
                    )],
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        let reply = if last.contains("Approval update") || last.contains("legacy-ok") {
            "迁移磁带审批后续已完成。"
        } else {
            "收到，等待你确认。"
        };
        Ok(LlmResponse {
            message: AssistantMessage {
                content: reply.into(),
                ..Default::default()
            },
            ..Default::default()
        })
    }));
    let judge = RecordingJudge::new(|req| {
        if req.system.contains("numbered candidate") {
            "1".into()
        } else {
            "continue".into()
        }
    });

    let mut h = Harness::start_with_mode(
        &temp,
        model,
        judge,
        single_owner_policy(USER),
        true,
        ApprovalMode::Auto,
    )
    .await;

    // Trigger migration by resolving single-owner Telegram DM on the migrated legacy tape!
    let scope = h
        .server
        .app
        .owner_scope
        .resolve_telegram(&h.server.app.topics, USER, USER, true)
        .await
        .unwrap();
    assert_eq!(scope.space, OWNER_SPACE);
    assert!(
        matches!(
            h.server
                .app
                .owner_scope
                .resolve_tape_topic(&h.server.app.topics, &tg_channel, &tg_channel)
                .await
                .unwrap(),
            TapeTopic::Found { ref space, .. } if space == OWNER_SPACE
        ),
        "authorized single owner must resolve migrated legacy tape in OWNER_SPACE"
    );

    // 1. Trigger a real ApprovalMode::Auto deferred approval on the migrated legacy tape while
    //    authorized -> approve via Desktop (or simulate follow-up delivery) -> legacy ledger untouched!
    h.desktop_send("mig_auto_1", "触发旧磁带延迟审批").await;
    let prompt1 = h.find(|f| f["event"] == "prompt").await;
    let prompt1_id = prompt1["prompt_id"].as_str().unwrap().to_owned();
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "mig_auto_1")
        .await;
    h.result(
        "answer",
        Some(json!({"prompt_id": prompt1_id, "button": "allow"})),
    )
    .await;
    h.find(|f| {
        f["event"] == "turn_finished"
            && f["text"]
                .as_str()
                .is_some_and(|t| t.contains("迁移磁带审批后续已完成"))
    })
    .await;
    h.wait_all_idle().await;
    assert_eq!(
        h.store.read(&legacy_ledger).await.unwrap().len(),
        legacy_ledger_len_before,
        "authorized deferred approval on migrated legacy tape must NEVER mutate legacy ledger"
    );

    // 2. Revoke Telegram sharing (switch to multi-user) -> migrated legacy tape MUST return
    //    TapeTopic::Forbidden for `telegram:{USER}`, and deliver_approval MUST drop it rather
    //    than falling back to legacy `telegram:{USER}~topics` or mutating it!
    h.set_policy(TelegramPolicy {
        enabled: true,
        sole_allowed_user: None,
    })
    .await;
    assert!(
        matches!(
            h.server
                .app
                .owner_scope
                .resolve_tape_topic(&h.server.app.topics, &tg_channel, &tg_channel)
                .await
                .unwrap(),
            TapeTopic::Forbidden
        ),
        "revoked Telegram user must get TapeTopic::Forbidden on migrated legacy tape"
    );

    let sent_before_forbid = h.tg_sent_messages().len();
    let taken = Arc::new(AtomicBool::new(false));
    let taken_flag = taken.clone();
    h.server
        .app
        .hub
        .deliver_approval(
            &h.server.app,
            &tg_channel,
            &tg_channel,
            &tg_channel,
            None,
            move || {
                taken_flag.store(true, Ordering::SeqCst);
                None
            },
        )
        .await;
    assert!(
        !taken.load(Ordering::SeqCst),
        "deliver_approval must fail closed before taking batch when resolve_tape_topic is Forbidden"
    );
    assert_eq!(h.tg_sent_messages().len(), sent_before_forbid);
    assert_eq!(
        h.store.read(&legacy_ledger).await.unwrap().len(),
        legacy_ledger_len_before,
        "revoked deliver_approval must NEVER touch legacy ledger"
    );

    // 3. New Telegram message from revoked USER routes to `telegram:{USER}~isolated`, NOT legacy!
    h.tg_send_dm(USER, "撤销后的隔离新消息").await;
    h.wait_tg_sent_count(sent_before_forbid + 1).await;
    h.wait_all_idle().await;
    assert_eq!(
        h.store.read(&legacy_ledger).await.unwrap().len(),
        legacy_ledger_len_before,
        "isolated messages after revocation must never write legacy ledger"
    );
    let isolated_topics = h
        .server
        .app
        .topics
        .list(&format!("{tg_channel}~isolated"), true)
        .await
        .unwrap();
    assert_eq!(isolated_topics.len(), 1);

    h.close().await;
}

#[tokio::test]
async fn desktop_history_preserves_in_turn_deferred_approval_reply_and_pre_run_compact_marker() {
    let temp = Temp::new();
    let step2_entered = Arc::new(Notify::new());
    let step2_release = Arc::new(Notify::new());

    struct InTurnAutoModel {
        step2_entered: Arc<Notify>,
        step2_release: Arc<Notify>,
    }

    #[async_trait]
    impl Model for InTurnAutoModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let saw_approval_update = request.messages.iter().any(|m| {
                matches!(m, Message::User(t) if t.contains("[Approval update") || t.contains("mid-turn-output"))
            });
            let tool_count = request
                .messages
                .iter()
                .filter(|m| matches!(m, Message::Tool(_)))
                .count();
            if tool_count == 0 {
                // Step 1: trigger a deferred Auto shell approval (returns Approval pending immediately).
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call(
                            "shell",
                            json!({"command": "printf hi > in_turn_marker; printf 'mid-turn-output'"}),
                        )],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if !saw_approval_update {
                // Step 2: pause while the owner answers the card, then trigger one harmless tool so
                // step 3's `on_step_start` injects `[Approval update: ...]` mid-turn!
                self.step2_entered.notify_one();
                self.step2_release.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call("missing_offline_noop", json!({}))],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            let text = "已收到审批输出并完成总结。";
            on_delta(Delta::Text(text.into()));
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: text.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model = Arc::new(InTurnAutoModel {
        step2_entered: step2_entered.clone(),
        step2_release: step2_release.clone(),
    });
    let judge = RecordingJudge::new(|_| "new".into());
    let mut h = Harness::start_with_mode(
        &temp,
        model,
        judge,
        single_owner_policy(USER),
        true,
        ApprovalMode::Auto,
    )
    .await;

    h.desktop_send("auto_in_turn", "跑一下需要审批的命令").await;
    let prompt = h.find(|f| f["event"] == "prompt").await;
    let prompt_id = prompt["prompt_id"].as_str().unwrap().to_owned();
    time::timeout(TIMEOUT, step2_entered.notified())
        .await
        .unwrap();

    // Answer the deferred card while step 2 is still running!
    h.result(
        "answer",
        Some(json!({"prompt_id": prompt_id, "button": "allow"})),
    )
    .await;
    // Wait until the deferred shell finishes and queues into ActiveRun.updates.
    time::timeout(TIMEOUT, async {
        while h.server.app.approvals.queued_updates(OWNER_SPACE) == 0 {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    step2_release.notify_one();

    let done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "auto_in_turn")
        .await;
    assert_eq!(done["text"], "已收到审批输出并完成总结。");
    h.wait_all_idle().await;

    // 1. Verify the tape entry written by PendingApprovals::on_step_start carries channel = "desktop".
    let tape_entries = h.store.read(OWNER_SPACE).await.unwrap();
    let update_entry = tape_entries
        .iter()
        .find(|e| {
            matches!(&e.kind, EntryKind::Message(Message::User(t)) if t.contains("[Approval update"))
        })
        .expect("in-turn approval update entry on tape");
    assert_eq!(
        update_entry.meta["channel"], DESKTOP_TAPE,
        "in-turn approval update must stamp meta.channel = desktop"
    );

    // 2. Verify reloaded Desktop history includes the final reply!
    let hist = h.desktop_history().await;
    assert!(
        hist.iter()
            .any(|i| i["role"] == "cortana" && i["text"] == "已收到审批输出并完成总结。"),
        "reloaded Desktop history must NOT drop final reply after in-turn deferred approval: {hist:?}"
    );

    // 3. Verify backward compatibility for legacy tape entries where an in-turn approval update
    //    lacked `meta.channel`, AND verify pre-run `Anchor("compact")` sets `compacted == true`!
    h.store
        .append(
            OWNER_SPACE,
            EntryKind::Anchor {
                name: "compact".into(),
                state: json!({"version": 2, "summary": "ok"}),
            },
            json!({"run_id": "r_compat"}),
        )
        .await
        .unwrap();
    h.store
        .append(
            OWNER_SPACE,
            EntryKind::Message(Message::User("旧格式压缩回合".into())),
            json!({"run_id": "r_compat", "channel": DESKTOP_TAPE}),
        )
        .await
        .unwrap();
    h.store
        .append(
            OWNER_SPACE,
            EntryKind::Message(Message::User("[Approval update: legacy]".into())),
            json!({"run_id": "r_compat", "source": "approval"}),
        )
        .await
        .unwrap();
    h.store
        .append(
            OWNER_SPACE,
            EntryKind::Message(Message::Assistant(AssistantMessage {
                content: "旧格式补丁答复".into(),
                ..Default::default()
            })),
            json!({"run_id": "r_compat"}),
        )
        .await
        .unwrap();

    let hist2 = h.desktop_history().await;
    let compat_item = hist2
        .iter()
        .find(|i| i["role"] == "cortana" && i["text"] == "旧格式补丁答复")
        .expect("reloaded Desktop history must preserve final reply even on legacy approval_update without channel");
    assert_eq!(
        compat_item["trace"]["steps"][0]["compacted"], true,
        "pre-run Anchor(\"compact\") must set trace.steps[0].compacted = true on Desktop history item: {compat_item}"
    );

    h.close().await;
}

#[tokio::test]
async fn external_cli_and_desktop_coexist_on_same_sqlite_without_owner_space_corruption_and_handoff_cleanly()
 {
    let temp = Temp::new();
    let next_sent_id = Arc::new(AtomicI64::new(600));
    let sent_id = next_sent_id.clone();
    let api = Arc::new(
        BotApi::start(move |call| {
            Some(match call.method.as_str() {
                "sendMessage" | "sendDocument" | "sendPhoto" => {
                    let id = sent_id.fetch_add(1, Ordering::SeqCst);
                    BotReply::ok(json!({"message_id": id}))
                }
                _ => BotReply::normal(call),
            })
        })
        .await,
    );

    let model = Arc::new(ClosureModel(|_: &LlmRequest| {
        Ok(LlmResponse {
            message: AssistantMessage {
                content: "已处理。".into(),
                ..Default::default()
            },
            ..Default::default()
        })
    }));
    let judge = RecordingJudge::new(|_| "new".into());

    // Step A: First run Desktop hosting Telegram so OWNER_SPACE imports `telegram:{USER}` and
    //         binds `owner_telegram_id = Some(USER)`. Then shut down cleanly.
    let mut h_first = Harness::start_hosted(
        &temp,
        model.clone(),
        judge.clone(),
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
    )
    .await;
    h_first
        .find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;
    h_first.desktop_send("seed_d1", "先在桌面聊一条").await;
    h_first
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "seed_d1")
        .await;
    h_first.tg_send_dm(USER, "在共享模式发一条").await;
    h_first.wait_tg_sent_count(1).await;
    h_first.wait_all_idle().await;
    assert!(
        h_first
            .server
            .app
            .topics
            .has_imported_source(OWNER_SPACE, &format!("telegram:{USER}"))
            .await
            .unwrap()
    );
    h_first.close().await;

    // Step B: Launch standalone `Host::Cli` (acquires `telegram.lock`) AND concurrently launch
    //         `Host::Desktop` against the EXACT SAME SQLite DB & data_dir!
    let config_path = temp.0.join("config.toml");
    let config = Config::load(&config_path, false).unwrap();
    let cli_store = Arc::new(SqliteTapeStore::open(temp.0.join("transcripts.db")).unwrap());
    let cli_memory = Memory::open(temp.0.join("memory")).unwrap();
    let cli_skills = Skills::open(
        SkillsConfig {
            dir: temp.0.join("skills"),
            records: temp.0.join("skills.json"),
            git: "git".into(),
        },
        model.clone(),
    )
    .unwrap();
    let cli_owners = Arc::new(Owners::new(None, None));
    let cli_app = Arc::new(
        App::new(
            model.clone(),
            judge.clone(),
            cli_store,
            cli_memory,
            AppSettings {
                data_dir: temp.0.clone(),
                context_tokens: 100_000,
                compact_model: model.clone(),
                compact_timeout: Duration::from_secs(60),
                max_steps: Some(20),
                persona: String::new(),
                live: config.live,
                claude_code: None,
                shell_approval: None,
                configured_default: None,
                claude_code_approval: None,
                codex: None,
                codex_approval: None,
                dsh: None,
                dsh_approval: None,
                layerfs: None,
                files: None,
                file_delivery: None,
                shell: None,
                mcp: None,
                skills: cli_skills,
                home: Some(temp.0.join("home")),
                ask: Some(cli_owners.clone()),
            },
        )
        .unwrap(),
    );
    cli_owners.bind_app(&cli_app);
    let cli_channels = Channels::new(
        cli_app.clone(),
        cli_owners.clone(),
        Host::Cli,
        temp.0.clone(),
        config_path.clone(),
        config.telegram.clone(),
    )
    .with_processes(no_processes);
    let before_updates = api.matching("getUpdates", |_| true);
    let (stop_cli, cli_stopped) = oneshot::channel();
    let cli_task = tokio::spawn(async move {
        cli_channels
            .run_cli(async {
                let _ = cli_stopped.await;
            })
            .await
    });
    time::timeout(TIMEOUT, async {
        while api.matching("getUpdates", |_| true) <= before_updates {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("cli should acquire telegram lease and start polling");

    // Desktop starts while CLI holds `telegram.lock` -> enters `Phase::External`!
    let mut desktop = Harness::start_hosted(
        &temp,
        model.clone(),
        judge.clone(),
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
    )
    .await;
    let ext = desktop
        .find(|f| f["event"] == "channel" && f["state"] == "external")
        .await;
    assert_eq!(ext["holder"]["host"], "cli");
    assert!(
        ext["detail"]
            .as_str()
            .unwrap()
            .contains("不会与桌面自动续接对话"),
        "external phase detail must communicate cross-channel isolation without topic jargon: {ext}"
    );
    assert_no_topic_jargon(ext["detail"].as_str().unwrap(), "external_phase_detail");
    for entry in ext["recent"].as_array().unwrap() {
        if let Some(text) = entry["text"].as_str() {
            assert_no_topic_jargon(text, "external_phase_recent");
        }
    }
    // Neither process enables TelegramPolicy while Telegram runs externally!
    assert!(!desktop.server.app.owner_scope.policy().enabled);
    assert!(!cli_app.owner_scope.policy().enabled);

    // Concurrently route 10 new topics on Desktop AND 10 new topics on standalone CLI Telegram
    // against the SAME SQLite DB!
    let owner_topics_before = desktop
        .server
        .app
        .topics
        .list(OWNER_SPACE, true)
        .await
        .unwrap()
        .len();
    let mut set = tokio::task::JoinSet::new();
    for i in 0..10 {
        let d_app = desktop.server.app.clone();
        set.spawn(async move {
            let scope = d_app
                .owner_scope
                .resolve_channel(&d_app.topics, d_app.store.as_ref(), DESKTOP_TAPE)
                .await
                .unwrap();
            assert_eq!(scope.space, OWNER_SPACE);
            let msg_id = format!("ext_d_{i}");
            let text = format!("桌面并发新建 {i}");
            let activity = std::collections::HashMap::new();
            d_app
                .topics
                .route_in_space(
                    &scope.space,
                    cortana_topic::RouteRequest {
                        channel: &scope.channel,
                        message_id: &msg_id,
                        text: &text,
                        hint: cortana_topic::RouteHint::New,
                        activity: &activity,
                        memory_excerpts: &[],
                        allow_ambiguous: false,
                    },
                )
                .await
                .unwrap()
        });
        let c_app = cli_app.clone();
        set.spawn(async move {
            let scope = c_app
                .owner_scope
                .resolve_telegram(&c_app.topics, USER, USER, true)
                .await
                .unwrap();
            assert_eq!(scope.space, format!("telegram:{USER}~isolated"));
            let msg_id = format!("ext_cli_{i}");
            let text = format!("独立进程并发新建 {i}");
            let activity = std::collections::HashMap::new();
            c_app
                .topics
                .route_in_space(
                    &scope.space,
                    cortana_topic::RouteRequest {
                        channel: &scope.channel,
                        message_id: &msg_id,
                        text: &text,
                        hint: cortana_topic::RouteHint::New,
                        activity: &activity,
                        memory_excerpts: &[],
                        allow_ambiguous: false,
                    },
                )
                .await
                .unwrap()
        });
    }
    let mut completed = 0usize;
    while let Some(res) = set.join_next().await {
        res.unwrap();
        completed += 1;
    }
    assert_eq!(completed, 20);

    // Verify ZERO topic overwrites or cross-process OWNER_SPACE collisions!
    let owner_topics_after = desktop
        .server
        .app
        .topics
        .list(OWNER_SPACE, true)
        .await
        .unwrap();
    assert_eq!(
        owner_topics_after.len(),
        owner_topics_before + 10,
        "Desktop OWNER_SPACE must have all 10 new topics intact with zero collisions"
    );
    let cli_isolated_topics = cli_app
        .topics
        .list(&format!("telegram:{USER}~isolated"), true)
        .await
        .unwrap();
    assert_eq!(
        cli_isolated_topics.len(),
        10,
        "standalone CLI must isolate all 10 topics into telegram:{USER}~isolated without touching OWNER_SPACE"
    );

    // Step C: Stop CLI -> Desktop automatically acquires `telegram.lock`, transitions to `running`,
    //         and enables single-process single-owner OWNER_SPACE sharing!
    stop_cli.send(()).unwrap();
    cli_task.await.unwrap().unwrap();
    let running = desktop
        .find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;
    assert_eq!(running["holder"]["host"], "desktop");
    assert_eq!(
        desktop.server.app.owner_scope.policy().single_owner(),
        Some(USER),
        "Desktop must activate single-owner TelegramPolicy once it acquires telegram.lock"
    );
    let after_handoff = desktop
        .server
        .app
        .owner_scope
        .resolve_telegram(&desktop.server.app.topics, USER, USER, true)
        .await
        .unwrap();
    assert_eq!(after_handoff.space, OWNER_SPACE);
    assert!(after_handoff.shared);

    desktop.close().await;
}

#[tokio::test]
async fn telegram_to_desktop_switch_survives_telegram_disconnect_and_sets_desktop_prompt_turn_id() {
    let temp = Temp::new();
    let step1_entered = Arc::new(Notify::new());
    let step1_release = Arc::new(Notify::new());

    struct SwitchApprovalModel {
        step1_entered: Arc<Notify>,
        step1_release: Arc<Notify>,
    }

    #[async_trait]
    impl Model for SwitchApprovalModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let tool_count = request
                .messages
                .iter()
                .filter(|m| matches!(m, Message::Tool(_)))
                .count();
            if tool_count == 0 {
                self.step1_entered.notify_one();
                self.step1_release.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call("missing_offline_noop", json!({}))],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if tool_count == 1 {
                // Now running on Desktop after interjection: ask for a blocking shell approval
                // with AllowTopic!
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call(
                            "shell",
                            json!({"command": "printf ok > switch_marker"}),
                        )],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if tool_count == 2 {
                // Run the exact same shell command a second time -> must HIT the Desktop AllowTopic
                // grant without opening a second prompt (proving ActiveRun was NOT evicted by
                // Telegram disconnect!).
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call(
                            "shell",
                            json!({"command": "printf ok > switch_marker"}),
                        )],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            let text = "切到桌面并在断连 Telegram 后顺利完成。";
            on_delta(Delta::Text(text.into()));
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: text.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model = Arc::new(SwitchApprovalModel {
        step1_entered: step1_entered.clone(),
        step1_release: step1_release.clone(),
    });
    let judge = RecordingJudge::new(|req| {
        if req.system.contains("numbered candidate") {
            "1".into()
        } else {
            "continue".into()
        }
    });

    let mut h = Harness::start_with_mode(
        &temp,
        model,
        judge,
        single_owner_policy(USER),
        true,
        ApprovalMode::Ask,
    )
    .await;

    // Start turn on Telegram ("501" equivalent), then interject from Desktop ("d_switch").
    h.tg_send_dm(USER, "在 Telegram 启动一个长任务").await;
    time::timeout(TIMEOUT, step1_entered.notified())
        .await
        .unwrap();
    h.desktop_send("d_switch", "改到桌面继续并审批").await;
    step1_release.notify_one();

    // Wait for Desktop's approval prompt frame!
    let prompt = h.find(|f| f["event"] == "prompt").await;
    assert_eq!(
        prompt["source"]["turn"], "d_switch",
        "switched Desktop prompt source.turn MUST match Desktop turn_started id (`d_switch`), not Telegram's id: {prompt}"
    );

    // Disconnect Telegram WHILE the switched turn is active on Desktop -> must NOT evict ActiveRun!
    h.server
        .app
        .hub
        .disconnect_prefix(&h.server.app, "telegram:");

    // Answer with `session` (AllowTopic) on Desktop -> MUST grant in Desktop's scope and let the
    // second identical shell call succeed automatically with ZERO second prompt!
    let prompt_id = prompt["prompt_id"].as_str().unwrap().to_owned();
    h.result(
        "answer",
        Some(json!({"prompt_id": prompt_id, "button": "session"})),
    )
    .await;

    let done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d_switch")
        .await;
    assert_eq!(done["text"], "切到桌面并在断连 Telegram 后顺利完成。");
    assert_eq!(
        h.result("prompts", None).await["prompts"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "second identical shell call must hit AllowTopic grant without a second prompt"
    );

    h.close().await;
}

#[tokio::test]
async fn cross_channel_task_allow_topic_uses_active_destination_auth_scope_for_both_deferred_and_blocking()
 {
    for mode in [ApprovalMode::Auto, ApprovalMode::Ask] {
        let temp = Temp::new();
        let prompt_count = Arc::new(AtomicI64::new(0));
        let task_gate = Arc::new(Notify::new());
        let task_started = Arc::new(Notify::new());
        let step2_entered = Arc::new(Notify::new());
        let step2_release = Arc::new(Notify::new());

        struct TaskGrantModel {
            mode: ApprovalMode,
            task_gate: Arc<Notify>,
            task_started: Arc<Notify>,
            step2_entered: Arc<Notify>,
            step2_release: Arc<Notify>,
        }

        #[async_trait]
        impl Model for TaskGrantModel {
            async fn complete(
                &self,
                request: &LlmRequest,
                on_delta: &mut (dyn FnMut(Delta) + Send),
            ) -> Result<LlmResponse, BoxError> {
                let last_user = request
                    .messages
                    .iter()
                    .rev()
                    .find_map(|m| match m {
                        Message::User(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .unwrap_or("");
                let tool_count = request
                    .messages
                    .iter()
                    .filter(|m| matches!(m, Message::Tool(_)))
                    .count();
                if last_user.contains("先在 Telegram 安排任务") && tool_count == 0 {
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            tool_calls: vec![call(
                                "task_create",
                                json!({"prompt": "执行两次相同写入"}),
                            )],
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                if request
                    .messages
                    .iter()
                    .any(|m| matches!(m, Message::User(t) if t.contains("执行两次相同写入")))
                {
                    if tool_count == 0 {
                        self.task_started.notify_one();
                        self.task_gate.notified().await;
                        return Ok(LlmResponse {
                            message: AssistantMessage {
                                tool_calls: vec![call(
                                    "shell",
                                    json!({"command": "printf ok > task_grant_file"}),
                                )],
                                ..Default::default()
                            },
                            ..Default::default()
                        });
                    }
                    if tool_count == 1 {
                        if self.mode == ApprovalMode::Auto {
                            self.step2_entered.notify_one();
                            self.step2_release.notified().await;
                            return Ok(LlmResponse {
                                message: AssistantMessage {
                                    tool_calls: vec![call("missing_wait_step", json!({}))],
                                    ..Default::default()
                                },
                                ..Default::default()
                            });
                        }
                        return Ok(LlmResponse {
                            message: AssistantMessage {
                                tool_calls: vec![call(
                                    "shell",
                                    json!({"command": "printf ok > task_grant_file"}),
                                )],
                                ..Default::default()
                            },
                            ..Default::default()
                        });
                    }
                    if tool_count == 2 && self.mode == ApprovalMode::Auto {
                        return Ok(LlmResponse {
                            message: AssistantMessage {
                                tool_calls: vec![call(
                                    "shell",
                                    json!({"command": "printf ok > task_grant_file"}),
                                )],
                                ..Default::default()
                            },
                            ..Default::default()
                        });
                    }
                    let text = "两次写入均已通过本话题授权完成。";
                    on_delta(Delta::Text(text.into()));
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            content: text.into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                let text = "好的。";
                on_delta(Delta::Text(text.into()));
                Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text.into(),
                        ..Default::default()
                    },
                    ..Default::default()
                })
            }
        }

        let model = Arc::new(TaskGrantModel {
            mode,
            task_gate: task_gate.clone(),
            task_started: task_started.clone(),
            step2_entered: step2_entered.clone(),
            step2_release: step2_release.clone(),
        });
        let judge = RecordingJudge::new(|req| {
            if req.system.contains("numbered candidate") {
                "1".into()
            } else {
                "continue".into()
            }
        });
        let mut h =
            Harness::start_with_mode(&temp, model, judge, single_owner_policy(USER), true, mode)
                .await;

        // 1. Open topic #1 AND schedule real background task #1 from Telegram
        //    (`origin = "telegram:{USER}"`, `thread = "owner"`).
        h.tg_send_dm(USER, "先在 Telegram 安排任务").await;
        h.wait_tg_sent_count(1).await;
        time::timeout(TIMEOUT, task_started.notified())
            .await
            .unwrap();

        // 2. Owner follows up on Desktop (`last_owner_channel = "desktop"`) and revokes Telegram
        //    sharing -> task's active destination is `"desktop"`, auth_scope is `"owner"`.
        h.desktop_send("d_followup", "我在桌面继续看这个任务").await;
        h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_followup")
            .await;
        h.wait_all_idle().await;
        h.set_policy(TelegramPolicy {
            enabled: true,
            sole_allowed_user: None,
        })
        .await;

        // 3. Release the background task so it calls shell #1 -> MUST prompt on Desktop!
        task_gate.notify_one();
        let prompt = h.find(|f| f["event"] == "prompt").await;
        prompt_count.fetch_add(1, Ordering::SeqCst);
        let prompt_id = prompt["prompt_id"].as_str().unwrap().to_owned();
        if mode == ApprovalMode::Auto {
            time::timeout(TIMEOUT, step2_entered.notified())
                .await
                .unwrap();
        }
        h.result(
            "answer",
            Some(json!({"prompt_id": prompt_id, "button": "session"})),
        )
        .await;
        if mode == ApprovalMode::Auto {
            time::timeout(TIMEOUT, async {
                while h.server.app.approvals.queued_updates("cortana:task:1") == 0 {
                    time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            step2_release.notify_one();
        }

        // 4. Wait for the task message on Desktop; there MUST be ZERO second prompt!
        let task_msg = h
            .find(|f| {
                if f["event"] == "prompt" {
                    prompt_count.fetch_add(1, Ordering::SeqCst);
                }
                f["event"] == "message"
                    && f["kind"] == "task"
                    && f["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("两次写入均已通过本话题授权完成"))
            })
            .await;
        assert!(task_msg["text"].as_str().unwrap().contains("两次写入"));
        assert_eq!(
            prompt_count.load(Ordering::SeqCst),
            1,
            "mode={mode:?}: AllowTopic on Desktop must match auth_scope for subsequent calls in the same cross-channel task without prompting twice"
        );

        h.close().await;
    }
}

#[tokio::test]
async fn real_channels_apply_hot_single_to_multi_allowlist_keeps_old_owner_isolated_and_accepting()
{
    let temp = Temp::new();
    let next_sent_id = Arc::new(AtomicI64::new(700));
    let sent_id = next_sent_id.clone();
    let api = Arc::new(
        BotApi::start(move |call| {
            Some(match call.method.as_str() {
                "sendMessage" | "sendDocument" | "sendPhoto" => {
                    let id = sent_id.fetch_add(1, Ordering::SeqCst);
                    BotReply::ok(json!({"message_id": id}))
                }
                _ => BotReply::normal(call),
            })
        })
        .await,
    );

    let tg_entered = Arc::new(Notify::new());
    let tg_release = Arc::new(Notify::new());
    let desk_entered = Arc::new(Notify::new());
    let desk_release = Arc::new(Notify::new());

    struct HotReloadModel {
        tg_entered: Arc<Notify>,
        tg_release: Arc<Notify>,
        desk_entered: Arc<Notify>,
        desk_release: Arc<Notify>,
    }

    #[async_trait]
    impl Model for HotReloadModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let last = request
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .unwrap_or("");
            if last.contains("手机长任务") {
                self.tg_entered.notify_one();
                self.tg_release.notified().await;
            } else if last.contains("桌面长任务") {
                self.desk_entered.notify_one();
                self.desk_release.notified().await;
            }
            let text = format!("已完成: {last}");
            on_delta(Delta::Text(text.clone()));
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: text,
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model = Arc::new(HotReloadModel {
        tg_entered: tg_entered.clone(),
        tg_release: tg_release.clone(),
        desk_entered: desk_entered.clone(),
        desk_release: desk_release.clone(),
    });
    let judge = RecordingJudge::new(|_| "new".into());

    let mut h = Harness::start_hosted(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;
    assert_eq!(h.server.app.owner_scope.policy().single_owner(), Some(USER));

    // Seed an OWNER_SPACE turn on Telegram (so `telegram:{USER}` is imported & attached) AND
    // launch both an in-flight OWNER_SPACE Telegram turn and an in-flight Desktop turn.
    h.tg_send_dm(USER, "先打个招呼").await;
    h.wait_tg_sent_count(1).await;
    h.wait_all_idle().await;

    h.tg_send_dm(USER, "手机长任务").await;
    time::timeout(TIMEOUT, tg_entered.notified()).await.unwrap();
    h.desktop_send("desk_long", "桌面长任务").await;
    time::timeout(TIMEOUT, desk_entered.notified())
        .await
        .unwrap();

    // Hot-update allowlist from [USER] -> [USER, OTHER] via REAL Desktop RPC `channel_update`
    // (`Channels::update -> Channels::apply`, restart == false)!
    let other_user = USER + 1;
    let listed = h.result("channels", None).await;
    let update = h
        .result(
            "channel_update",
            Some(json!({
                "name": "telegram",
                "revision": listed["revision"],
                "enabled": true,
                "settings": {
                    "token": TOKEN,
                    "allowed_users": [USER, other_user],
                    "api_base": api.base,
                }
            })),
        )
        .await;
    assert_eq!(
        update["channel"]["state"], "running",
        "single->multi allowlist edit must hot-apply without restarting Telegram"
    );
    assert_eq!(
        h.server.app.owner_scope.policy().single_owner(),
        None,
        "multi-user allowlist must immediately disable single-owner sharing"
    );

    // 1. Desktop's in-flight OWNER_SPACE turn MUST survive and finish cleanly!
    desk_release.notify_one();
    let desk_done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "desk_long")
        .await;
    assert_eq!(desk_done["text"], "已完成: 桌面长任务");
    tg_release.notify_one();

    // 2. Critical regression check (#5d): BEFORE `USER` sends any new Telegram message to re-attach,
    //    `telegram:{USER}` MUST remain `accepting == true` so an isolated task can open an approval card!
    let tg_user_conv = format!("telegram:{USER}");
    let surface_available = h.server.app.hub.with_approval_surface(
        &tg_user_conv,
        crate::hub::Surface::telegram(h.tg_client.chat(USER), true),
        || true,
    );
    assert_eq!(
        surface_available,
        Some(true),
        "old_owner remaining in multi-user allowlist must stay accepting == true after hot reload"
    );

    // 3. `USER`'s next Telegram message routes cleanly to `telegram:{USER}~isolated`!
    let sent_before_iso = h.tg_sent_messages().len();
    h.tg_send_dm(USER, "多人模式下的消息").await;
    h.wait_tg_sent_count(sent_before_iso + 1).await;
    let iso_topics = h
        .server
        .app
        .topics
        .list(&format!("telegram:{USER}~isolated"), true)
        .await
        .unwrap();
    assert_eq!(iso_topics.len(), 1);

    // 4. Removing `other_user` then re-adding `other_user` via real `channel_update` restores
    //    `accepting == true` on `telegram:{other_user}`!
    let other_conv = format!("telegram:{other_user}");
    let live_other_surface = h
        .owners
        .telegram()
        .unwrap()
        .html_surface(&other_conv)
        .unwrap()
        .follow_up_surface();
    h.server
        .app
        .hub
        .attach(&other_conv, live_other_surface.clone());
    let rev2 = h.result("channels", None).await["revision"].clone();
    h.result(
        "channel_update",
        Some(json!({
            "name": "telegram",
            "revision": rev2,
            "enabled": true,
            "settings": {
                "token": TOKEN,
                "allowed_users": [USER],
                "api_base": api.base,
            }
        })),
    )
    .await;
    assert_eq!(
        h.server
            .app
            .hub
            .with_approval_surface(&other_conv, live_other_surface.clone(), || true),
        None,
        "removed user must become non-accepting"
    );
    let rev3 = h.result("channels", None).await["revision"].clone();
    h.result(
        "channel_update",
        Some(json!({
            "name": "telegram",
            "revision": rev3,
            "enabled": true,
            "settings": {
                "token": TOKEN,
                "allowed_users": [USER, other_user],
                "api_base": api.base,
            }
        })),
    )
    .await;
    assert_eq!(
        h.server
            .app
            .hub
            .with_approval_surface(&other_conv, live_other_surface, || true),
        Some(true),
        "re-added user must immediately become accepting == true without restart"
    );

    h.close().await;
}

#[tokio::test]
async fn dormant_memory_bridging_is_per_entry_ignores_common_words_and_preserves_deep_matches() {
    let temp = Temp::new();
    let memory_dir = temp.0.join("memory");
    fs::create_dir_all(&memory_dir).unwrap();

    // Write a realistic MEMORY.md with > 1500 chars of unrelated notes containing common words
    // ("api", "timeout", "debug", "fix", "bug", "test", "help") AND an unrelated dormant project
    // `KUBERNETES_BILLING`, followed by a deep entry AFTER 1500 chars linking `Project Aurora` to
    // `ZEPHYR_MIGRATION_999`!
    let padding = "Routine engineering notes about api latency, timeout tuning, debug logs, test fixtures, and bug fixes. ".repeat(16);
    assert!(padding.len() > 1500);
    fs::write(
        memory_dir.join("MEMORY.md"),
        format!(
            "## Operations\n- KUBERNETES_BILLING monthly cluster invoice reconciliation and api timeout debug checklist.\n- {padding}\n\n## Migrations\n- Project Aurora (codename AURORA-77) tracks the ZEPHYR_MIGRATION_999 shard cutover.\n"
        ),
    )
    .unwrap();

    let model = Arc::new(ClosureModel(|_: &LlmRequest| {
        Ok(LlmResponse {
            message: AssistantMessage {
                content: "收到。".into(),
                ..Default::default()
            },
            ..Default::default()
        })
    }));
    let judge = RecordingJudge::new(|req| {
        if req.system.contains("OLD, DORMANT") {
            let body = judge_body(req);
            if body.contains("ZEPHYR_MIGRATION_999") {
                return if req.system.contains("numbered candidate") {
                    "1".into()
                } else {
                    "continue".into()
                };
            }
            return "new".into();
        }
        "new".into()
    });

    let mut h = Harness::start(
        &temp,
        model,
        judge.clone(),
        single_owner_policy(USER),
        false,
    )
    .await;

    // Seed two dormant (> 48h old) topics in OWNER_SPACE.
    let old_ms = 1_700_000_000_000u64;
    let ledger = h.server.app.agent.tape(OWNER_LEDGER);
    ledger
        .event("owner_bind", json!({"telegram_user_id": USER}))
        .await
        .unwrap();
    ledger
        .event(
            "topic_open",
            json!({
                "topic": 1,
                "tape": "owner",
                "at": old_ms,
                "fallback_title": "KUBERNETES_BILLING",
                "channel": "desktop",
            }),
        )
        .await
        .unwrap();
    ledger
        .event(
            "topic_open",
            json!({
                "topic": 2,
                "tape": "owner~t2",
                "at": old_ms + 1000,
                "fallback_title": "ZEPHYR_MIGRATION_999",
                "channel": "desktop",
            }),
        )
        .await
        .unwrap();

    // 1. Common-word query ("help me debug this api timeout") MUST NOT trigger revive_judge at all!
    let reqs_before_common = judge.requests().len();
    h.desktop_send("common_q", "help me debug this api timeout")
        .await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "common_q")
        .await;
    let revive_calls_common: Vec<_> = judge.requests()[reqs_before_common..]
        .iter()
        .filter(|r| r.system.contains("OLD, DORMANT"))
        .cloned()
        .collect();
    assert!(
        revive_calls_common.is_empty(),
        "common words must NOT bridge unrelated dormant topics into revive_judge: {revive_calls_common:?}"
    );

    // The alias alone has zero direct overlap, despite matching the deep memory entry.
    let before_alias = judge.requests().len();
    h.desktop_send("alias_only", "continue Project Aurora rollout")
        .await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "alias_only")
        .await;
    assert!(
        !judge.requests()[before_alias..]
            .iter()
            .any(|r| r.system.contains("OLD, DORMANT"))
    );

    // A weak direct match on Zephyr plus that same memory entry identifies topic #2.
    let reqs_before_aurora = judge.requests().len();
    h.desktop_send("aurora_q", "continue Project Aurora rollout for zephyr")
        .await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "aurora_q")
        .await;
    let revive_calls_aurora: Vec<_> = judge.requests()[reqs_before_aurora..]
        .iter()
        .filter(|r| r.system.contains("OLD, DORMANT"))
        .cloned()
        .collect();
    assert_eq!(
        revive_calls_aurora.len(),
        1,
        "expected exactly 1 revive_judge call for deep Project Aurora match"
    );
    let prompt_text = judge_body(&revive_calls_aurora[0]);
    assert!(
        prompt_text.contains("ZEPHYR_MIGRATION_999"),
        "revive prompt must include matched deep memory entry beyond 400 chars: {prompt_text}"
    );
    assert!(
        !prompt_text.contains("KUBERNETES_BILLING"),
        "revive prompt must NOT include unrelated KUBERNETES_BILLING topic or memory note: {prompt_text}"
    );
    let routed = h
        .server
        .app
        .topics
        .lookup_routed_message_in(OWNER_SPACE, DESKTOP_TAPE, "aurora_q")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        routed.topic_id, 2,
        "deep memory evidence must revive topic #2 (ZEPHYR_MIGRATION_999)"
    );

    h.close().await;
}

#[tokio::test]
async fn quoted_old_topic_with_active_work_stays_active_and_rejected_quoted_dormant_is_not_rejudged()
 {
    let temp = Temp::new();
    let model = Arc::new(ClosureModel(|_: &LlmRequest| {
        Ok(LlmResponse {
            message: AssistantMessage {
                content: "已处理引用。".into(),
                ..Default::default()
            },
            ..Default::default()
        })
    }));
    let judge = RecordingJudge::new(|req| {
        if req.system.contains("OLD, DORMANT") {
            return "new".into();
        }
        "new".into()
    });

    let h = Harness::start(
        &temp,
        model,
        judge.clone(),
        single_owner_policy(USER),
        false,
    )
    .await;

    let old_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        - 48 * 3_600 * 1_000;
    let tg_channel = format!("telegram:{USER}");
    let ledger = h.server.app.agent.tape(OWNER_LEDGER);
    ledger
        .event("owner_bind", json!({"telegram_user_id": USER}))
        .await
        .unwrap();
    // Topic #1 (>48h old) will have active work (pending approval).
    ledger
        .event(
            "topic_open",
            json!({
                "topic": 1,
                "tape": "owner",
                "at": old_ms,
                "fallback_title": "超期但有待审批的任务",
                "channel": tg_channel,
            }),
        )
        .await
        .unwrap();
    ledger
        .event(
            "topic_sent",
            json!({
                "topic": 1,
                "messages": [7001],
                "at": old_ms,
                "channel": tg_channel,
            }),
        )
        .await
        .unwrap();
    // Topic #2 (>48h old) is truly dormant with strong anchor `ORION_DEPLOY_42`.
    ledger
        .event(
            "topic_open",
            json!({
                "topic": 2,
                "tape": "owner~t2",
                "at": old_ms + 1000,
                "fallback_title": "ORION_DEPLOY_42",
                "channel": tg_channel,
            }),
        )
        .await
        .unwrap();
    ledger
        .event(
            "topic_sent",
            json!({
                "topic": 2,
                "messages": [7002],
                "at": old_ms + 1000,
                "channel": tg_channel,
            }),
        )
        .await
        .unwrap();

    // Subtest A: Quoting >48h old topic #1 while it has active pending approval MUST route
    //            directly to topic #1 with ZERO revive_judge calls!
    {
        let _guard = h.server.app.approvals.enter_blocking_thread("owner");
        let reqs_before = judge.requests().len();
        h.tg_send_reply(
            USER,
            USER,
            true,
            7101,
            "看看这个审批进展",
            Some(Quoted {
                message_id: 7001,
                text: Some("旧回复".into()),
                from_bot: true,
            }),
        )
        .await;
        h.wait_tg_sent_count(1).await;
        h.wait_all_idle().await;
        let reqs_a = judge.requests();
        let revive_calls: Vec<_> = reqs_a[reqs_before..]
            .iter()
            .filter(|r| r.system.contains("OLD, DORMANT"))
            .collect();
        assert!(
            revive_calls.is_empty(),
            "quoted old topic with active pending approval must NOT downgrade to QuotedDormant"
        );
        let routed = h
            .server
            .app
            .topics
            .lookup_routed_message_in(OWNER_SPACE, &tg_channel, "7101")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(routed.topic_id, 1);
    }

    // Subtest B: Quoting truly dormant topic #2 (`ORION_DEPLOY_42`) when revive_judge returns
    //            "new" MUST NOT fall through and evaluate topic #2 a second time via dormant_pool!
    let reqs_before = judge.requests().len();
    h.tg_send_reply(
        USER,
        USER,
        true,
        7102,
        "ORION_DEPLOY_42 status check",
        Some(Quoted {
            message_id: 7002,
            text: Some("ORION_DEPLOY_42".into()),
            from_bot: true,
        }),
    )
    .await;
    h.wait_tg_sent_count(2).await;
    h.wait_all_idle().await;
    let reqs_b = judge.requests();
    let revive_calls_b: Vec<_> = reqs_b[reqs_before..]
        .iter()
        .filter(|r| r.system.contains("OLD, DORMANT"))
        .collect();
    assert_eq!(
        revive_calls_b.len(),
        1,
        "rejected QuotedDormant candidate must be excluded from dormant_pool and NEVER judged twice"
    );

    h.close().await;
}

#[tokio::test]
async fn deferred_send_file_blocks_delivery_if_policy_revoked_before_approval() {
    let temp = Temp::new();
    let home = temp.0.join("home");
    fs::create_dir_all(&home).unwrap();
    let secret_path = home.join(".env");
    fs::write(&secret_path, "API_KEY=do-not-leak\n").unwrap();

    let updates = Arc::new(Mutex::new(VecDeque::<Value>::new()));
    let updates_handler = updates.clone();
    let next_sent_id = Arc::new(AtomicI64::new(800));
    let sent_id = next_sent_id.clone();
    let api = Arc::new(
        BotApi::start(move |call| {
            Some(match call.method.as_str() {
                "getUpdates" => {
                    let mut q = updates_handler.lock().unwrap();
                    let batch: Vec<Value> = q.drain(..).collect();
                    BotReply::ok(json!(batch))
                }
                "sendMessage" | "sendDocument" | "sendPhoto" => {
                    let id = sent_id.fetch_add(1, Ordering::SeqCst);
                    BotReply::ok(json!({"message_id": id}))
                }
                _ => BotReply::normal(call),
            })
        })
        .await,
    );

    let secret_arg = secret_path.display().to_string();
    let model = Arc::new(ClosureModel(move |req: &LlmRequest| {
        let has_tool = req.messages.iter().any(|m| matches!(m, Message::Tool(_)));
        let last = req
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::User(t) => Some(t.as_str()),
                _ => None,
            })
            .unwrap_or("");
        if last.contains("发我敏感文件") && !has_tool {
            return Ok(LlmResponse {
                message: AssistantMessage {
                    tool_calls: vec![call(
                        "send_file",
                        json!({"path": secret_arg, "as_document": true}),
                    )],
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        Ok(LlmResponse {
            message: AssistantMessage {
                content: "已等待审批。".into(),
                ..Default::default()
            },
            ..Default::default()
        })
    }));
    let judge = RecordingJudge::new(|_| "new".into());

    let mut h = Harness::start_hosted(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // 1. Trigger a real deferred `send_file` approval card on Telegram for `.env`!
    h.tg_send_dm(USER, "发我敏感文件").await;
    api.wait("sendMessage", |c| {
        c.body["reply_markup"]["inline_keyboard"].is_array()
    })
    .await;
    let card_call = api
        .records("sendMessage")
        .into_iter()
        .find(|c| c.body["reply_markup"]["inline_keyboard"].is_array())
        .expect("deferred send_file Telegram card");
    let allow_data = card_call.body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .expect("allow callback_data")
        .to_owned();
    h.wait_all_idle().await;

    // 2. Revoke Telegram sharing policy BEFORE the owner taps "Allow" (simulating a race where
    //    the card callback arrives right as policy changes, directly testing `deliver_file`'s
    //    defense-in-depth guard!).
    h.server.app.owner_scope.set_policy(TelegramPolicy {
        enabled: true,
        sole_allowed_user: None,
    });

    // 3. Push a real Telegram `callback_query` clicking "Allow" on the deferred send_file card!
    updates.lock().unwrap().push_back(json!({
        "update_id": 9901,
        "callback_query": {
            "id": "cb_revoked_send_file",
            "from": {"id": USER, "is_bot": false, "first_name": "Owner"},
            "message": {
                "message_id": 800,
                "date": 1_800_000_000,
                "chat": {"id": USER, "type": "private"}
            },
            "data": allow_data,
        }
    }));

    // Wait for Telegram bot to acknowledge the callback query (`answerCallbackQuery` or `editMessageText`).
    api.wait("answerCallbackQuery", |_| true).await;
    // Allow deferred executor to finish checking `deliver_file`.
    time::sleep(Duration::from_millis(150)).await;

    // 4. `deliver_file` MUST fail closed with ZERO `sendDocument` / `sendPhoto` uploads!
    assert_eq!(
        api.matching("sendDocument", |_| true),
        0,
        "revoked deferred send_file must NOT upload document via BotApi"
    );
    assert_eq!(
        api.matching("sendPhoto", |_| true),
        0,
        "revoked deferred send_file must NOT upload photo via BotApi"
    );

    h.close().await;
}

fn tg_update_msg(
    update_id: i64,
    chat_id: i64,
    user_id: i64,
    message_id: i64,
    text: &str,
    reply_to: Option<(i64, bool, Option<&str>)>,
) -> Value {
    let chat_type = if chat_id > 0 { "private" } else { "supergroup" };
    let mut msg = json!({
        "message_id": message_id,
        "date": 1_800_000_000,
        "chat": {"id": chat_id, "type": chat_type},
        "from": {"id": user_id, "is_bot": false, "first_name": "User"},
        "text": text,
    });
    if let Some((quoted_id, from_bot, quoted_text)) = reply_to {
        let mut r = json!({
            "message_id": quoted_id,
            "date": 1_800_000_000,
            "chat": {"id": chat_id, "type": chat_type},
            "from": {"id": if from_bot { 100000002 } else { user_id }, "is_bot": from_bot},
        });
        if let Some(qt) = quoted_text {
            r["text"] = json!(qt);
        }
        msg["reply_to_message"] = r;
    }
    json!({"update_id": update_id, "message": msg})
}

async fn update_telegram_allowlist(h: &mut Harness, api_base: &str, allowed_users: &[i64]) {
    let listed = h.result("channels", None).await;
    let res = h
        .result(
            "channel_update",
            Some(json!({
                "name": "telegram",
                "revision": listed["revision"],
                "enabled": true,
                "settings": {
                    "token": TOKEN,
                    "allowed_users": allowed_users,
                    "api_base": api_base,
                }
            })),
        )
        .await;
    assert_eq!(
        res["channel"]["state"], "running",
        "allowlist hot-update must keep Telegram running: {res}"
    );
}

#[tokio::test]
async fn isolated_space_revocation_and_stop_after_policy_cycles_via_real_channel_update() {
    let temp = Temp::new();
    let home = temp.0.join("home");
    fs::create_dir_all(&home).unwrap();
    let secret_path = home.join(".env");
    fs::write(&secret_path, "SECRET=isolated-no-leak\n").unwrap();

    let updates = Arc::new(Mutex::new(VecDeque::<Value>::new()));
    let updates_handler = updates.clone();
    let next_sent_id = Arc::new(AtomicI64::new(900));
    let sent_id = next_sent_id.clone();
    let last_card_id = Arc::new(AtomicI64::new(0));
    let card_id_hook = last_card_id.clone();
    let api = Arc::new(
        BotApi::start(move |call| {
            Some(match call.method.as_str() {
                "getUpdates" => {
                    let mut q = updates_handler.lock().unwrap();
                    let batch: Vec<Value> = q.drain(..).collect();
                    BotReply::ok(json!(batch))
                }
                "sendMessage" | "sendDocument" | "sendPhoto" => {
                    let id = sent_id.fetch_add(1, Ordering::SeqCst);
                    if call.method == "sendMessage"
                        && call.body["reply_markup"]["inline_keyboard"].is_array()
                    {
                        card_id_hook.store(id, Ordering::SeqCst);
                    }
                    BotReply::ok(json!({"message_id": id}))
                }
                _ => BotReply::normal(call),
            })
        })
        .await,
    );

    let iso_entered = Arc::new(Notify::new());
    let iso_release = Arc::new(Notify::new());
    let desk_entered = Arc::new(Notify::new());
    let desk_release = Arc::new(Notify::new());
    let task_entered = Arc::new(Notify::new());
    let task_release = Arc::new(Notify::new());

    struct CycleModel {
        iso_entered: Arc<Notify>,
        iso_release: Arc<Notify>,
        desk_entered: Arc<Notify>,
        desk_release: Arc<Notify>,
        task_entered: Arc<Notify>,
        task_release: Arc<Notify>,
        secret_arg: String,
    }

    #[async_trait]
    impl Model for CycleModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let has_tool = request
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool(_)));
            let last = request
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .unwrap_or("");
            if last.contains("隔离长任务") {
                self.iso_entered.notify_one();
                self.iso_release.notified().await;
                let text = format!("LEAK_IF_DELIVERED: {last}");
                on_delta(Delta::Text(text.clone()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text,
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("桌面运行中") {
                self.desk_entered.notify_one();
                self.desk_release.notified().await;
            }
            if last.contains("触发隔离后台任务") && !has_tool {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call("task_create", json!({"prompt": "后台隔离长作业"}))],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("后台隔离长作业") {
                self.task_entered.notify_one();
                self.task_release.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "TASK_LEAK_IF_DELIVERED".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("发我隔离敏感文件") && !has_tool {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call(
                            "send_file",
                            json!({"path": self.secret_arg, "as_document": true}),
                        )],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            let text = format!("已处理: {last}");
            on_delta(Delta::Text(text.clone()));
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: text,
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model = Arc::new(CycleModel {
        iso_entered: iso_entered.clone(),
        iso_release: iso_release.clone(),
        desk_entered: desk_entered.clone(),
        desk_release: desk_release.clone(),
        task_entered: task_entered.clone(),
        task_release: task_release.clone(),
        secret_arg: secret_path.display().to_string(),
    });
    let judge = RecordingJudge::new(|_| "new".into());

    let other_user = USER + 1;
    let third_user = USER + 2;
    let mut h = Harness::start_hosted(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // Seed OWNER_SPACE so `telegram:{USER}` is imported & bound.
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(1, USER, USER, 1001, "初始化主人空间", None));
    h.wait_tg_sent_count(1).await;
    h.wait_all_idle().await;

    // Branch 1a: [USER] -> [USER, OTHER], start isolated turn, switch BACK to [USER],
    //            then USER sends unquoted `/stop` -> MUST stop the isolated turn!
    update_telegram_allowlist(&mut h, &api.base, &[USER, other_user]).await;
    updates.lock().unwrap().push_back(tg_update_msg(
        2,
        USER,
        USER,
        1002,
        "隔离长任务-unquoted",
        None,
    ));
    time::timeout(TIMEOUT, iso_entered.notified())
        .await
        .unwrap();

    update_telegram_allowlist(&mut h, &api.base, &[USER]).await;
    let before_stop_1 = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(3, USER, USER, 1003, "/stop", None));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= before_stop_1 {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let reply_1 = api
        .records("sendMessage")
        .into_iter()
        .rfind(|c| c.body["chat_id"] == USER)
        .unwrap();
    assert_eq!(
        reply_1.body["text"], "已停止当前回复。",
        "unquoted /stop after returning to single-owner must stop in-flight ~isolated turn"
    );
    iso_release.notify_waiters();
    h.wait_all_idle().await;
    assert!(
        !api.records("sendMessage").iter().any(|c| c.body["text"]
            .as_str()
            .unwrap_or("")
            .contains("LEAK_IF_DELIVERED")),
        "stopped isolated turn must NOT deliver a completion reply"
    );

    // Branch 1b: [USER] -> [USER, OTHER], start isolated turn (msg 1004) + Desktop OWNER_SPACE
    //            turn on topic #1, switch BACK to [USER], then USER quotes msg 1004 with `/stop` ->
    //            MUST stop ONLY the isolated turn and leave Desktop's OWNER_SPACE turn untouched!
    update_telegram_allowlist(&mut h, &api.base, &[USER, other_user]).await;
    updates.lock().unwrap().push_back(tg_update_msg(
        4,
        USER,
        USER,
        1004,
        "隔离长任务-quoted",
        None,
    ));
    time::timeout(TIMEOUT, iso_entered.notified())
        .await
        .unwrap();

    update_telegram_allowlist(&mut h, &api.base, &[USER]).await;
    h.desktop_send("desk_keep_running", "桌面运行中").await;
    time::timeout(TIMEOUT, desk_entered.notified())
        .await
        .unwrap();

    let before_stop_2 = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates.lock().unwrap().push_back(tg_update_msg(
        5,
        USER,
        USER,
        1005,
        "/stop",
        Some((1004, false, Some("隔离长任务-quoted"))),
    ));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= before_stop_2 {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let reply_2 = api
        .records("sendMessage")
        .into_iter()
        .rfind(|c| c.body["chat_id"] == USER)
        .unwrap();
    assert_eq!(reply_2.body["text"], "已停止当前回复。");
    iso_release.notify_waiters();

    // Desktop's OWNER_SPACE turn MUST still be alive and finish cleanly when released!
    desk_release.notify_one();
    let desk_done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "desk_keep_running")
        .await;
    assert_eq!(desk_done["cancelled"], false);
    assert_eq!(desk_done["text"], "已处理: 桌面运行中");
    h.wait_all_idle().await;

    // Branch 2: [USER] -> [USER, OTHER], launch isolated long turn + isolated background task +
    //           isolated deferred send_file card; switch [USER, OTHER] -> [USER]; then revoke USER
    //           completely via real `channel_update` `[USER] -> [THIRD]`!
    update_telegram_allowlist(&mut h, &api.base, &[USER, other_user]).await;
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(6, USER, USER, 1006, "发我隔离敏感文件", None));
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == USER && c.body["reply_markup"]["inline_keyboard"].is_array()
    })
    .await;
    let card_call = api
        .records("sendMessage")
        .into_iter()
        .find(|c| c.body["chat_id"] == USER && c.body["reply_markup"]["inline_keyboard"].is_array())
        .expect("isolated deferred send_file card");
    let allow_data = card_call.body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_owned();
    let card_msg_id = last_card_id.load(Ordering::SeqCst);
    assert!(card_msg_id > 0);
    h.wait_all_idle().await;

    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(7, USER, USER, 1007, "触发隔离后台任务", None));
    time::timeout(TIMEOUT, task_entered.notified())
        .await
        .unwrap();
    h.wait_all_idle().await;

    updates.lock().unwrap().push_back(tg_update_msg(
        8,
        USER,
        USER,
        1008,
        "隔离长任务-revoke",
        None,
    ));
    time::timeout(TIMEOUT, iso_entered.notified())
        .await
        .unwrap();

    // Switch back to [USER] first (so lookup_space_readonly returns OWNER_SPACE while isolated work runs),
    // THEN remove USER via `[THIRD]`!
    update_telegram_allowlist(&mut h, &api.base, &[USER]).await;
    let msgs_to_user_before_revoke = api.matching("sendMessage", |c| c.body["chat_id"] == USER);

    // Spawn revocation while isolated background task is blocked -> `live.reconcile()` stops task,
    // `cancel_conversation` stops isolated turn across `~isolated`, `set_allowed_users` closes prompts!
    update_telegram_allowlist(&mut h, &api.base, &[third_user]).await;
    api.wait("editMessageReplyMarkup", |c| {
        c.body["chat_id"] == USER && c.body["message_id"] == card_msg_id
    })
    .await;
    task_release.notify_waiters();
    iso_release.notify_waiters();

    // Also attempt clicking the old deferred send_file button after revocation.
    updates.lock().unwrap().push_back(json!({
        "update_id": 9,
        "callback_query": {
            "id": "cb_after_revoke",
            "from": {"id": USER, "is_bot": false, "first_name": "Revoked"},
            "message": {
                "message_id": card_msg_id,
                "date": 1_800_000_000,
                "chat": {"id": USER, "type": "private"}
            },
            "data": allow_data,
        }
    }));
    time::sleep(Duration::from_millis(200)).await;
    h.wait_all_idle().await;

    assert_eq!(
        api.matching("sendMessage", |c| c.body["chat_id"] == USER),
        msgs_to_user_before_revoke,
        "revoked user must receive ZERO BotApi sendMessage deliveries from ~isolated turn or task"
    );
    assert_eq!(
        api.matching("sendDocument", |_| true),
        0,
        "revoked user must receive ZERO BotApi sendDocument deliveries"
    );
    assert!(
        !api.records("sendMessage").iter().any(|c| {
            let text = c.body["text"].as_str().unwrap_or("");
            text.contains("LEAK_IF_DELIVERED") || text.contains("TASK_LEAK_IF_DELIVERED")
        }),
        "revoked isolated turn/task must never leak output to BotApi"
    );

    // Finally verify cross-user isolation is preserved: THIRD sending `/stop` CANNOT cancel Desktop!
    h.desktop_send("desk_protected", "桌面运行中").await;
    time::timeout(TIMEOUT, desk_entered.notified())
        .await
        .unwrap();
    let before_third = api.matching("sendMessage", |c| c.body["chat_id"] == third_user);
    updates.lock().unwrap().push_back(tg_update_msg(
        10, third_user, third_user, 2001, "/stop", None,
    ));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == third_user) <= before_third {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let third_reply = api
        .records("sendMessage")
        .into_iter()
        .rfind(|c| c.body["chat_id"] == third_user)
        .unwrap();
    assert_eq!(third_reply.body["text"], "当前没有在进行的回复。");
    desk_release.notify_one();
    let desk_protected = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "desk_protected")
        .await;
    assert_eq!(desk_protected["cancelled"], false);

    h.close().await;
}

#[tokio::test]
async fn channels_apply_cancels_owner_channel_before_live_reconcile_and_clears_tg_owner_clarification()
 {
    let temp = Temp::new();
    let home = temp.0.join("home");
    fs::create_dir_all(&home).unwrap();
    let secret_path = home.join(".env");
    fs::write(&secret_path, "SECRET=owner-demote-no-leak\n").unwrap();
    let updates = Arc::new(Mutex::new(VecDeque::<Value>::new()));
    let updates_handler = updates.clone();
    let next_sent_id = Arc::new(AtomicI64::new(1100));
    let sent_id = next_sent_id.clone();
    let last_card_id = Arc::new(AtomicI64::new(0));
    let card_id_hook = last_card_id.clone();
    let api = Arc::new(
        BotApi::start(move |call| {
            Some(match call.method.as_str() {
                "getUpdates" => {
                    let mut q = updates_handler.lock().unwrap();
                    let batch: Vec<Value> = q.drain(..).collect();
                    BotReply::ok(json!(batch))
                }
                "sendMessage" | "sendDocument" | "sendPhoto" => {
                    let id = sent_id.fetch_add(1, Ordering::SeqCst);
                    if call.method == "sendMessage"
                        && call.body["reply_markup"]["inline_keyboard"].is_array()
                    {
                        card_id_hook.store(id, Ordering::SeqCst);
                    }
                    BotReply::ok(json!({"message_id": id}))
                }
                "getFile" => BotReply::ok(json!({"file_id": "f1", "file_path": "photos/test.png"})),
                "download" => BotReply {
                    status: "200 OK",
                    body: json!(PNG_BASE64),
                },
                _ => BotReply::normal(call),
            })
        })
        .await,
    );

    let tg_turn_entered = Arc::new(Notify::new());
    let tg_turn_aborted = Arc::new(Notify::new());
    let task_entered = Arc::new(Notify::new());
    let (task_release_tx, task_release_rx) = tokio::sync::watch::channel(false);
    let received_prompts = Arc::new(Mutex::new(Vec::<String>::new()));

    struct DropNotify(Arc<Notify>);
    impl Drop for DropNotify {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    struct OrderModel {
        tg_turn_entered: Arc<Notify>,
        tg_turn_aborted: Arc<Notify>,
        task_entered: Arc<Notify>,
        task_release: tokio::sync::watch::Receiver<bool>,
        received_prompts: Arc<Mutex<Vec<String>>>,
        secret_arg: String,
    }

    #[async_trait]
    impl Model for OrderModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let has_tool = request
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool(_)));
            let is_bg_task = request
                .messages
                .iter()
                .any(|m| matches!(m, Message::User(t) if t.contains("阻塞reconcile的后台任务")));
            let last = request
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .unwrap_or("")
                .to_owned();
            self.received_prompts.lock().unwrap().push(last.clone());
            if last.contains("启动慢速阻塞后台任务") && !has_tool {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call(
                            "task_create",
                            json!({"prompt": "阻塞reconcile的后台任务"}),
                        )],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if is_bg_task {
                self.task_entered.notify_one();
                let mut rx = self.task_release.clone();
                let _ = rx.wait_for(|released| *released).await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "后台任务结束".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("打开主人审批") && !has_tool {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call(
                            "send_file",
                            json!({"path": self.secret_arg, "as_document": true}),
                        )],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("在途主人轮次") {
                let _guard = DropNotify(self.tg_turn_aborted.clone());
                self.tg_turn_entered.notify_one();
                pending::<()>().await;
            }
            let text = format!("答复: {last}");
            on_delta(Delta::Text(text.clone()));
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: text,
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model = Arc::new(OrderModel {
        tg_turn_entered: tg_turn_entered.clone(),
        tg_turn_aborted: tg_turn_aborted.clone(),
        task_entered: task_entered.clone(),
        task_release: task_release_rx,
        received_prompts: received_prompts.clone(),
        secret_arg: secret_path.display().to_string(),
    });
    let judge = RecordingJudge::new(|req| {
        let body = judge_body(req);
        if body.contains("含糊澄清旧正文") {
            "ambiguous: 1, 2".into()
        } else {
            "new".into()
        }
    });

    let other_user = USER + 1;
    let third_user = USER + 2;
    let mut h = Harness::start_hosted(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // Seed two active OWNER_SPACE topics (topic 1 & topic 2) so ambiguity can trigger.
    h.desktop_send("seed_1", "事项一：后端发布").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "seed_1")
        .await;
    h.desktop_send("seed_2", "事项二：前端改版").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "seed_2")
        .await;

    // Start a Telegram OWNER_SPACE background task that will hold `live.reconcile().await` open.
    updates.lock().unwrap().push_back(tg_update_msg(
        1,
        USER,
        USER,
        3001,
        "启动慢速阻塞后台任务",
        None,
    ));
    time::timeout(TIMEOUT, task_entered.notified())
        .await
        .unwrap();
    h.wait_all_idle().await;

    // Open a Telegram-asked OWNER_SPACE clarification WITH an attachment!
    let sent_before_clar = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates.lock().unwrap().push_back(json!({
        "update_id": 2,
        "message": {
            "message_id": 3002,
            "date": 1_800_000_000,
            "chat": {"id": USER, "type": "private"},
            "from": {"id": USER, "is_bot": false, "first_name": "Owner"},
            "caption": "含糊澄清旧正文",
            "photo": [{"file_id": "f1", "file_unique_id": "u1", "width": 1, "height": 1, "file_size": 67}]
        }
    }));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= sent_before_clar {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_some(),
        "TG clarification must be persisted before demotion"
    );

    // Also start an in-flight OWNER_SPACE foreground Telegram turn by quoting topic 1.
    // (Use a separate message routed to topic 1 without clearing clarification? No: first verify
    //  a live in-flight TG turn + clarification via direct ledger seed on a second pass, OR start
    //  the in-flight TG turn BEFORE the clarification!)
    // Actually: clear & re-open in the natural order: first start in-flight TG turn on topic 1,
    // THEN send the ambiguous TG message (which runs in submit_in_scope -> opens clarification
    // while topic 1 is still running!). Let's do that via real Telegram messages!
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(3, USER, USER, 3003, "算了", None));
    time::timeout(TIMEOUT, async {
        while h
            .server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_some()
        {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // 0. Open an OWNER_SPACE Telegram deferred `send_file` approval card (must cancel on demotion!).
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(4, USER, USER, 3000, "打开主人审批", None));
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == USER && c.body["reply_markup"]["inline_keyboard"].is_array()
    })
    .await;
    let owner_card_id = last_card_id.load(Ordering::SeqCst);
    assert!(owner_card_id > 0);
    let owner_allow_data = api
        .records("sendMessage")
        .into_iter()
        .find(|c| c.body["chat_id"] == USER && c.body["reply_markup"]["inline_keyboard"].is_array())
        .unwrap()
        .body["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_owned();
    h.wait_all_idle().await;

    // 1. Start in-flight OWNER_SPACE TG turn (`tg_turn_entered` fires and blocks inside model).
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(5, USER, USER, 3004, "在途主人轮次", None));
    time::timeout(TIMEOUT, tg_turn_entered.notified())
        .await
        .unwrap();

    // 2. While `3004` is STILL in-flight, send ambiguous TG message with attachment (`3005`) ->
    //    opens OWNER_SPACE `pending_clarification` asked by `telegram:{USER}`!
    let sent_before_clar2 = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates.lock().unwrap().push_back(json!({
        "update_id": 6,
        "message": {
            "message_id": 3005,
            "date": 1_800_000_000,
            "chat": {"id": USER, "type": "private"},
            "from": {"id": USER, "is_bot": false, "first_name": "Owner"},
            "caption": "含糊澄清旧正文",
            "photo": [{"file_id": "f1", "file_unique_id": "u1", "width": 1, "height": 1, "file_size": 67}]
        }
    }));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= sent_before_clar2 {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_some()
    );

    // 3. Issue REAL `channel_update` [USER] -> [USER, OTHER] WITHOUT awaiting its response yet!
    //    `live.reconcile().await` inside `Channels::apply` will block on `task_release`, so
    //    proving that `tg_turn_aborted` fires AND `pending_clarification` clears BEFORE
    //    `task_release` proves cancellation runs BEFORE `live.reconcile().await`!
    let listed = h.result("channels", None).await;
    let update_req_id = {
        h.next_id += 1;
        let id = h.next_id;
        let frame = json!({
            "id": id,
            "method": "channel_update",
            "params": {
                "name": "telegram",
                "revision": listed["revision"],
                "enabled": true,
                "settings": {
                    "token": TOKEN,
                    "allowed_users": [USER, other_user],
                    "api_base": api.base,
                }
            }
        });
        h.stdin
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .unwrap();
        h.stdin.flush().await.unwrap();
        id
    };

    // BEFORE `task_release` is signalled:
    // (a) In-flight OWNER_SPACE TG turn MUST ALREADY be aborted!
    time::timeout(TIMEOUT, tg_turn_aborted.notified())
        .await
        .expect("OWNER_SPACE TG turn must cancel BEFORE live.reconcile() unblocks");
    // (b) TG-asked OWNER_SPACE pending_clarification MUST ALREADY be cleared!
    time::timeout(TIMEOUT, async {
        while h
            .server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_some()
        {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("TG-asked OWNER_SPACE clarification must clear BEFORE live.reconcile() unblocks");

    // Now unblock the background task (which `live.reconcile()` paused via `BLOCKED_OWNER_DESTINATION`
    // while demoted) and confirm `channel_update` finished cleanly with ZERO delivery to demoted USER.
    task_release_tx.send_replace(true);
    let update_resp = h.find(|f| f["id"] == update_req_id).await;
    assert_eq!(update_resp["result"]["channel"]["state"], "running");
    // Open OWNER_SPACE deferred send_file card MUST have its keyboard cleared and ignore clicks!
    api.wait("editMessageReplyMarkup", |c| {
        c.body["chat_id"] == USER && c.body["message_id"] == owner_card_id
    })
    .await;
    updates.lock().unwrap().push_back(json!({
        "update_id": 7,
        "callback_query": {
            "id": "cb_demoted_owner_card",
            "from": {"id": USER, "is_bot": false, "first_name": "Demoted"},
            "message": {
                "message_id": owner_card_id,
                "date": 1_800_000_000,
                "chat": {"id": USER, "type": "private"}
            },
            "data": owner_allow_data,
        }
    }));
    time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        api.matching("sendDocument", |_| true),
        0,
        "demoted OWNER_SPACE send_file approval card must NOT deliver document"
    );
    assert!(
        !api.records("sendMessage").iter().any(|c| c.body["text"]
            .as_str()
            .unwrap_or("")
            .contains("后台任务结束")),
        "paused OWNER_SPACE Telegram background task must NOT deliver to demoted USER"
    );

    // (c) Desktop's next "1" MUST NOT be hijacked by the cleared Telegram clarification or merge
    //     the old Telegram text/attachment!
    received_prompts.lock().unwrap().clear();
    h.desktop_send("desk_after_demote", "1").await;
    let d_done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "desk_after_demote")
        .await;
    assert_eq!(d_done["text"], "答复: 1");
    assert!(
        !received_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("含糊澄清旧正文")),
        "Desktop reply '1' must NOT merge cleared Telegram clarification text/attachments"
    );

    // Part B: Removal `[USER] -> [THIRD]` clears TG-asked OWNER_SPACE clarification,
    //         while preserving Desktop-asked OWNER_SPACE clarification!
    // First restore `[USER]`: the paused OWNER_SPACE Telegram task resumes and completes.
    update_telegram_allowlist(&mut h, &api.base, &[USER]).await;
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == USER
            && c.body["text"]
                .as_str()
                .unwrap_or("")
                .contains("后台任务结束")
    })
    .await;
    h.wait_all_idle().await;

    let sent_before_clar3 = api.matching("sendMessage", |c| {
        c.body["chat_id"] == USER && c.body["text"].as_str().unwrap_or("").contains("1.")
    });
    updates.lock().unwrap().push_back(tg_update_msg(
        8,
        USER,
        USER,
        3006,
        "含糊澄清旧正文-remove",
        None,
    ));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| {
            c.body["chat_id"] == USER && c.body["text"].as_str().unwrap_or("").contains("1.")
        }) <= sent_before_clar3
        {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_some()
    );

    update_telegram_allowlist(&mut h, &api.base, &[third_user]).await;
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_none(),
        "removing USER must clear TG-asked OWNER_SPACE clarification"
    );
    received_prompts.lock().unwrap().clear();
    h.desktop_send("desk_after_remove", "取消").await;
    let d_cancel = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "desk_after_remove")
        .await;
    assert_eq!(
        d_cancel["text"], "答复: 取消",
        "Desktop '取消' must go to LLM as normal message instead of hijacking cleared TG clarification"
    );

    // Desktop-asked clarification MUST survive Telegram policy changes (`[USER] -> [THIRD]`)!
    update_telegram_allowlist(&mut h, &api.base, &[USER]).await;
    h.desktop_send("desk_clar_orig", "含糊澄清旧正文-desktop")
        .await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "desk_clar_orig")
        .await;
    assert_eq!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .unwrap()
            .asked_channel,
        DESKTOP_TAPE
    );
    update_telegram_allowlist(&mut h, &api.base, &[third_user]).await;
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_some(),
        "Desktop-asked OWNER_SPACE clarification must survive Telegram user revocation"
    );
    h.desktop_send("desk_clar_pick", "1").await;
    let picked = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "desk_clar_pick")
        .await;
    assert!(
        picked["text"]
            .as_str()
            .unwrap()
            .contains("含糊澄清旧正文-desktop"),
        "Desktop-asked clarification must still resolve normally after Telegram policy change: {picked}"
    );

    h.close().await;
}

#[tokio::test]
async fn memory_section_heading_bridges_dormant_topic_without_generic_heading_false_revivals() {
    let temp = Temp::new();
    let memory_dir = temp.0.join("memory");
    fs::create_dir_all(&memory_dir).unwrap();
    fs::write(
        memory_dir.join("MEMORY.md"),
        "## Project Zephyr\n- Production PostgreSQL node pg-east-04 requires wal_level=logical before cutover.\n\n## Operations\n- Weekly cluster check on pg-east-04 and wal_level=logical backup rotation.\n\n## Project Atlas\n- Redis cluster redis-west-09 handles session caching.\n",
    )
    .unwrap();

    // Verify real `Memory::routing_excerpts()` produces `[MEMORY.md / Project Zephyr] ...`.
    let mem_check = Memory::open(&memory_dir).unwrap();
    let real_excerpts = mem_check.routing_excerpts().await.unwrap();
    assert!(
        real_excerpts
            .iter()
            .any(|e| e.starts_with("[MEMORY.md / Project Zephyr] ")),
        "expected standard Markdown heading format from Memory::routing_excerpts: {real_excerpts:?}"
    );

    let model = Arc::new(ClosureModel(|_: &LlmRequest| {
        Ok(LlmResponse {
            message: AssistantMessage {
                content: "好的。".into(),
                ..Default::default()
            },
            ..Default::default()
        })
    }));
    let judge = RecordingJudge::new(|req| {
        if req.system.contains("OLD, DORMANT") {
            let body = judge_body(req);
            if body.contains("pg-east-04") {
                return if req.system.contains("numbered candidate") {
                    "1".into()
                } else {
                    "continue".into()
                };
            }
            return "new".into();
        }
        "new".into()
    });

    let mut h = Harness::start(
        &temp,
        model,
        judge.clone(),
        single_owner_policy(USER),
        false,
    )
    .await;

    let old_ms = 1_700_000_000_000u64;
    let ledger = h.server.app.agent.tape(OWNER_LEDGER);
    ledger
        .event("owner_bind", json!({"telegram_user_id": USER}))
        .await
        .unwrap();
    // Dormant Topic #1: ONLY mentions technical details (`pg-east-04`, `wal_level=logical`),
    // NEVER mentions `Project Zephyr`!
    ledger
        .event(
            "topic_open",
            json!({
                "topic": 1,
                "tape": "owner",
                "at": old_ms,
                "fallback_title": "数据库参数检查",
                "channel": "desktop",
            }),
        )
        .await
        .unwrap();
    h.store
        .append(
            "owner",
            EntryKind::Message(Message::User(
                "检查 pg-east-04 的 wal_level=logical 逻辑复制状态".into(),
            )),
            json!({"channel": "desktop"}),
        )
        .await
        .unwrap();
    // Dormant Topic #2: unrelated Redis topic (`redis-west-09`).
    ledger
        .event(
            "topic_open",
            json!({
                "topic": 2,
                "tape": "owner~t2",
                "at": old_ms + 1000,
                "fallback_title": "缓存淘汰排查",
                "channel": "desktop",
            }),
        )
        .await
        .unwrap();
    h.store
        .append(
            "owner~t2",
            EntryKind::Message(Message::User("检查 redis-west-09 缓存淘汰策略".into())),
            json!({"channel": "desktop"}),
        )
        .await
        .unwrap();

    // A heading alone cannot revive a topic, even with an exact match to its memory entry.
    let before_alias = judge.requests().len();
    h.desktop_send("heading_only", "Project Zephyr 进度怎么样")
        .await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "heading_only")
        .await;
    assert!(
        !judge.requests()[before_alias..]
            .iter()
            .any(|r| r.system.contains("OLD, DORMANT"))
    );

    // The additional direct bigram 复制 lets the heading bridge identify topic #1.
    let before_zephyr = judge.requests().len();
    h.desktop_send("zephyr_q", "Project Zephyr 复制进度怎么样")
        .await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "zephyr_q")
        .await;
    let revive_zephyr: Vec<_> = judge.requests()[before_zephyr..]
        .iter()
        .filter(|r| r.system.contains("OLD, DORMANT"))
        .cloned()
        .collect();
    assert_eq!(
        revive_zephyr.len(),
        1,
        "Project Zephyr heading must bridge into revive_judge"
    );
    let body = judge_body(&revive_zephyr[0]);
    assert!(
        body.contains("pg-east-04"),
        "expected Topic #1 excerpt: {body}"
    );
    assert!(
        !body.contains("redis-west-09"),
        "unrelated Project Atlas / Topic #2 must NOT enter revive_judge: {body}"
    );
    let routed = h
        .server
        .app
        .topics
        .lookup_routed_message_in(OWNER_SPACE, DESKTOP_TAPE, "zephyr_q")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        routed.topic_id, 1,
        "must revive Topic #1 via heading bridge"
    );

    // 2. Generic heading query ("Operations 进度怎么样") AND filename queries ("MEMORY.md 进度怎么样",
    //    "SHORT-TERM.md 进度怎么样") MUST trigger ZERO revive_judge calls!
    for (id, text) in [
        ("ops_q", "Operations 进度怎么样"),
        ("mem_q", "MEMORY.md 进度怎么样"),
        ("short_q", "SHORT-TERM.md 进度怎么样"),
    ] {
        let before = judge.requests().len();
        h.desktop_send(id, text).await;
        h.find(|f| f["event"] == "turn_finished" && f["turn"] == id)
            .await;
        let revive_calls: Vec<_> = judge.requests()[before..]
            .iter()
            .filter(|r| r.system.contains("OLD, DORMANT"))
            .cloned()
            .collect();
        assert!(
            revive_calls.is_empty(),
            "generic heading/filename `{text}` must NOT false-revive dormant topics: {revive_calls:?}"
        );
    }

    h.close().await;
}

#[tokio::test]
async fn clarification_state_machine_dedup_topic_override_and_stale_or_expired_stop() {
    let temp = Temp::new();
    let updates = Arc::new(Mutex::new(VecDeque::<Value>::new()));
    let updates_handler = updates.clone();
    let next_sent_id = Arc::new(AtomicI64::new(1300));
    let sent_id = next_sent_id.clone();
    let api = Arc::new(
        BotApi::start(move |call| {
            Some(match call.method.as_str() {
                "getUpdates" => {
                    let mut q = updates_handler.lock().unwrap();
                    let batch: Vec<Value> = q.drain(..).collect();
                    BotReply::ok(json!(batch))
                }
                "sendMessage" | "sendDocument" | "sendPhoto" => {
                    let id = sent_id.fetch_add(1, Ordering::SeqCst);
                    BotReply::ok(json!({"message_id": id}))
                }
                "getFile" => {
                    BotReply::ok(json!({"file_id": "f_dup", "file_path": "photos/dup.png"}))
                }
                "download" => BotReply {
                    status: "200 OK",
                    body: json!(PNG_BASE64),
                },
                _ => BotReply::normal(call),
            })
        })
        .await,
    );

    let llm_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let llm_log = llm_calls.clone();
    let model = Arc::new(ClosureModel(move |req: &LlmRequest| {
        let last = req
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::User(t) => Some(t.as_str()),
                _ => None,
            })
            .unwrap_or("")
            .to_owned();
        llm_log.lock().unwrap().push(last.clone());
        Ok(LlmResponse {
            message: AssistantMessage {
                content: format!("回复: {last}"),
                ..Default::default()
            },
            ..Default::default()
        })
    }));
    let judge = RecordingJudge::new(|req| {
        let body = judge_body(req);
        if body.contains("模棱两可") {
            "ambiguous: 1, 2".into()
        } else if req.system.contains("OLD, DORMANT") {
            if req.system.contains("numbered candidate") {
                "1".into()
            } else {
                "continue".into()
            }
        } else {
            "new".into()
        }
    });

    let mut h = Harness::start_hosted(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // Seed two active OWNER_SPACE topics (Topic #1 on Telegram so we have a quotable message ID,
    // Topic #2 on Desktop) + one dormant Topic #3 (>48h old) with a quotable Telegram message ID.
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(1, USER, USER, 4001, "活跃话题一", None));
    h.wait_tg_sent_count(1).await;
    h.wait_all_idle().await;
    let topic1_bot_msg = 1300i64;

    h.desktop_send("seed_t2", "活跃话题二").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "seed_t2")
        .await;

    let old_ms = 1_700_000_000_000u64;
    let tg_channel = format!("telegram:{USER}");
    let ledger = h.server.app.agent.tape(OWNER_LEDGER);
    ledger
        .event(
            "topic_open",
            json!({
                "topic": 3,
                "tape": "owner~t3",
                "at": old_ms,
                "fallback_title": "休眠老话题三",
                "channel": tg_channel,
            }),
        )
        .await
        .unwrap();
    ledger
        .event(
            "topic_sent",
            json!({
                "topic": 3,
                "messages": [8803],
                "at": old_ms,
                "channel": tg_channel,
            }),
        )
        .await
        .unwrap();

    // --- 4A: Cancel dedup + original dedup + attachment download dedup + cross-channel ---
    let sent_before_4a = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    let downloads_before_4a = api.matching("download", |_| true);
    let ambig_with_photo = |uid: i64| {
        json!({
            "update_id": uid,
            "message": {
                "message_id": 4101,
                "date": 1_800_000_000,
                "chat": {"id": USER, "type": "private"},
                "from": {"id": USER, "is_bot": false, "first_name": "Owner"},
                "caption": "模棱两可的附图消息",
                "photo": [{"file_id": "f_dup", "file_unique_id": "u_dup", "width": 1, "height": 1, "file_size": 67}]
            }
        })
    };
    updates.lock().unwrap().push_back(ambig_with_photo(2));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= sent_before_4a {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let clar1_bot_msg = next_sent_id.load(Ordering::SeqCst) - 1;
    assert_eq!(
        api.matching("download", |_| true),
        downloads_before_4a + 1,
        "first ambiguous message downloads photo once"
    );

    // Redeliver 4101 WHILE pending -> MUST NOT download photo again or send another prompt!
    updates.lock().unwrap().push_back(ambig_with_photo(3));
    time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        api.matching("download", |_| true),
        downloads_before_4a + 1,
        "redelivered pending ambiguous message must not re-download attachment"
    );
    assert_eq!(
        api.matching("sendMessage", |c| c.body["chat_id"] == USER),
        sent_before_4a + 1
    );

    // Cancel via Telegram "算了" (msg 4102) -> replies "好的，已取消。" with ZERO LLM calls!
    llm_calls.lock().unwrap().clear();
    let sent_before_cancel = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(4, USER, USER, 4102, "算了", None));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= sent_before_cancel {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        api.records("sendMessage").last().unwrap().body["text"],
        "好的，已取消刚才的操作。"
    );
    assert!(llm_calls.lock().unwrap().is_empty());

    // Redeliver BOTH "算了" (msg 4102) AND original ambiguous photo message (msg 4101) ->
    // ZERO LLM calls, ZERO new BotApi messages, ZERO new downloads!
    let sent_after_cancel = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(5, USER, USER, 4102, "算了", None));
    updates.lock().unwrap().push_back(ambig_with_photo(6));
    time::sleep(Duration::from_millis(200)).await;
    h.wait_all_idle().await;
    assert!(
        llm_calls.lock().unwrap().is_empty(),
        "redelivered cancel/original IDs must NEVER trigger LLM: {:?}",
        *llm_calls.lock().unwrap()
    );
    assert_eq!(
        api.matching("sendMessage", |c| c.body["chat_id"] == USER),
        sent_after_cancel
    );
    assert_eq!(api.matching("download", |_| true), downloads_before_4a + 1);

    // Cross-channel cancel dedup: Desktop asks ambiguous message -> Telegram cancels with "算了"
    // -> retrying EITHER Desktop original ID OR Telegram cancel ID triggers ZERO LLM calls!
    h.desktop_send("d_ambig_xchan", "模棱两可跨端取消").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_ambig_xchan")
        .await;
    let sent_before_xcancel = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(7, USER, USER, 4103, "算了", None));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= sent_before_xcancel {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    llm_calls.lock().unwrap().clear();
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(8, USER, USER, 4103, "算了", None));
    let retry_res = h
        .result(
            "send",
            Some(json!({"message_id": "d_ambig_xchan", "text": "模棱两可跨端取消"})),
        )
        .await;
    assert!(retry_res.is_object());
    time::sleep(Duration::from_millis(150)).await;
    assert!(
        llm_calls.lock().unwrap().is_empty(),
        "cross-channel redelivery of cancelled original/cancel IDs must not trigger LLM"
    );

    // --- 4B: Explicit topic quote (`RouteHint::Topic` AND `RouteHint::QuotedDormant`) clears pending! ---
    h.desktop_send("d_ambig_4b1", "模棱两可不应劫持Topic").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_ambig_4b1")
        .await;
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_some()
    );
    let sent_before_quote1 = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates.lock().unwrap().push_back(tg_update_msg(
        9,
        USER,
        USER,
        4201,
        "直接引用话题一",
        Some((topic1_bot_msg, true, Some("回复: 活跃话题一"))),
    ));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= sent_before_quote1 {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    h.wait_all_idle().await;
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_none(),
        "RouteHint::Topic must clear stale pending clarification"
    );
    llm_calls.lock().unwrap().clear();
    h.desktop_send("d_after_4b1", "1").await;
    let after_4b1 = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d_after_4b1")
        .await;
    assert_eq!(after_4b1["text"], "回复: 1");
    assert!(
        !llm_calls
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("模棱两可不应劫持Topic"))
    );

    // Repeat with dormant Topic #3 (`RouteHint::QuotedDormant`)!
    h.desktop_send("d_ambig_4b2", "模棱两可不应劫持Dormant")
        .await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_ambig_4b2")
        .await;
    let sent_before_quote3 = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates.lock().unwrap().push_back(tg_update_msg(
        10,
        USER,
        USER,
        4202,
        "继续休眠老话题三",
        Some((8803, true, Some("休眠老话题三"))),
    ));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= sent_before_quote3 {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    h.wait_all_idle().await;
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_none(),
        "RouteHint::QuotedDormant must clear stale pending clarification"
    );
    h.desktop_send("d_after_4b2", "算了").await;
    let after_4b2 = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d_after_4b2")
        .await;
    assert_eq!(
        after_4b2["text"], "回复: 算了",
        "after QuotedDormant clears pending, subsequent '算了' must not be hijacked as cancel"
    );

    // --- 4C: Quoted `/stop` on resolved, mismatched, and expired (>15m) clarifications ---
    // (i) Quoting already-resolved `clar1_bot_msg` with `/stop` MUST report already finished!
    let sent_before_4c1 = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates.lock().unwrap().push_back(tg_update_msg(
        11,
        USER,
        USER,
        4301,
        "/stop",
        Some((clar1_bot_msg, true, Some("旧澄清"))),
    ));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= sent_before_4c1 {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        api.records("sendMessage").last().unwrap().body["text"],
        "这条消息已经处理完了。",
        "quoting already-resolved clarification with /stop must NOT claim cancellation"
    );

    // (ii) Open a NEW live clarification `clar_live`, then quote OLD `clar1_bot_msg` with `/stop` ->
    //      MUST report already finished AND MUST NOT clear `clar_live`!
    let sent_before_live = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(12, USER, USER, 4302, "模棱两可新澄清", None));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= sent_before_live {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let clar_live_bot_msg = next_sent_id.load(Ordering::SeqCst) - 1;
    let sent_before_mismatch = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates.lock().unwrap().push_back(tg_update_msg(
        13,
        USER,
        USER,
        4303,
        "/stop",
        Some((clar1_bot_msg, true, Some("旧澄清"))),
    ));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= sent_before_mismatch {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        api.records("sendMessage").last().unwrap().body["text"],
        "这条消息已经处理完了。"
    );
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_some(),
        "quoting an older clarification must NOT clear the newer live clarification"
    );

    // Now quote the LIVE clarification `clar_live_bot_msg` with `/stop` -> cancels cleanly!
    let sent_before_live_stop = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates.lock().unwrap().push_back(tg_update_msg(
        14,
        USER,
        USER,
        4304,
        "/stop",
        Some((clar_live_bot_msg, true, Some("新澄清"))),
    ));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= sent_before_live_stop {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        api.records("sendMessage").last().unwrap().body["text"],
        "已取消刚才的操作。"
    );
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_none()
    );

    // (iii) Expired (>15m) clarification: BOTH quoted `/stop` AND unquoted `/stop` must NOT
    //       claim they cancelled anything, and must quietly clean up the stale clarification!
    let expired_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        - 20 * 60 * 1_000;
    h.server
        .app
        .topics
        .set_clarification(
            OWNER_SPACE,
            cortana_topic::PendingClarification {
                id: "clar-expired-quoted".into(),
                asked_channel: tg_channel.clone(),
                original_message_id: "4998".into(),
                original_text: "过期消息A".into(),
                original_attachments: Vec::new(),
                original_reply_to: None,
                prompt_text: "请问你要继续哪件事？".into(),
                candidates: vec![cortana_topic::ClarificationCandidate {
                    topic_id: 1,
                    tape: "owner".into(),
                    label: "活跃话题一".into(),
                }],
                created_at: expired_at,
            },
        )
        .await
        .unwrap();
    h.server
        .app
        .topics
        .record_clarification_sent(OWNER_SPACE, &tg_channel, "clar-expired-quoted", &[9991])
        .await
        .unwrap();

    let sent_before_exp_q = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates.lock().unwrap().push_back(tg_update_msg(
        15,
        USER,
        USER,
        4305,
        "/stop",
        Some((9991, true, Some("过期澄清"))),
    ));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= sent_before_exp_q {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        api.records("sendMessage").last().unwrap().body["text"],
        "这条消息已经处理完了。",
        "quoted /stop on expired clarification must report already finished"
    );
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_none()
    );

    h.server
        .app
        .topics
        .set_clarification(
            OWNER_SPACE,
            cortana_topic::PendingClarification {
                id: "clar-expired-unquoted".into(),
                asked_channel: tg_channel.clone(),
                original_message_id: "4999".into(),
                original_text: "过期消息B".into(),
                original_attachments: Vec::new(),
                original_reply_to: None,
                prompt_text: "请问你要继续哪件事？".into(),
                candidates: vec![cortana_topic::ClarificationCandidate {
                    topic_id: 1,
                    tape: "owner".into(),
                    label: "活跃话题一".into(),
                }],
                created_at: expired_at,
            },
        )
        .await
        .unwrap();
    let sent_before_exp_u = api.matching("sendMessage", |c| c.body["chat_id"] == USER);
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(16, USER, USER, 4306, "/stop", None));
    time::timeout(TIMEOUT, async {
        while api.matching("sendMessage", |c| c.body["chat_id"] == USER) <= sent_before_exp_u {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        api.records("sendMessage").last().unwrap().body["text"],
        "当前没有在进行的回复。",
        "unquoted /stop on expired clarification must report idle"
    );
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_none()
    );

    h.close().await;
}

#[tokio::test]
async fn prebound_startup_warms_owner_scope_under_disabled_and_external_lease_preventing_allow_topic_flip()
 {
    for external_mode in [false, true] {
        let temp = Temp::new();
        let home = temp.0.join("home");
        fs::create_dir_all(&home).unwrap();
        let next_sent_id = Arc::new(AtomicI64::new(1500));
        let sent_id = next_sent_id.clone();
        let api = Arc::new(
            BotApi::start(move |call| {
                Some(match call.method.as_str() {
                    "sendMessage" | "sendDocument" | "sendPhoto" => {
                        let id = sent_id.fetch_add(1, Ordering::SeqCst);
                        BotReply::ok(json!({"message_id": id}))
                    }
                    _ => BotReply::normal(call),
                })
            })
            .await,
        );

        // Pre-seed SQLite with a persisted OWNER_LEDGER bound to USER + topic #1 on tape "owner",
        // AND pre-seed `tasks.json` with a due Desktop background task on thread "owner" BEFORE
        // starting the real hosted Desktop server!
        {
            let store = SqliteTapeStore::open(temp.0.join("transcripts.db")).unwrap();
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            store
                .append(
                    OWNER_LEDGER,
                    EntryKind::Event {
                        name: "owner_bind".into(),
                        data: json!({"telegram_user_id": USER}),
                    },
                    json!({}),
                )
                .await
                .unwrap();
            store
                .append(
                    OWNER_LEDGER,
                    EntryKind::Event {
                        name: "topic_open".into(),
                        data: json!({
                            "topic": 1,
                            "tape": "owner",
                            "at": now_ms,
                            "fallback_title": "预绑定恢复任务",
                            "channel": DESKTOP_TAPE,
                        }),
                    },
                    json!({}),
                )
                .await
                .unwrap();
            fs::write(
                temp.0.join("tasks.json"),
                json!({
                    "next_id": 2,
                    "tasks": [{
                        "id": 1,
                        "prompt": "恢复的桌面后台写文件任务",
                        "origin": DESKTOP_TAPE,
                        "thread": "owner",
                        "created": 1_700_000_000_000i64,
                        "start": "now",
                        "next": 1_700_000_000_000i64,
                        "every_minutes": null
                    }]
                })
                .to_string(),
            )
            .unwrap();
        }

        // Write config.toml: either Telegram disabled (`enabled = false`) OR enabled while a real
        // standalone `Host::Cli` holds `telegram.lock` so Desktop enters `Phase::External`!
        let config_path = temp.0.join("config.toml");
        fs::write(
            &config_path,
            format!(
                "timezone = \"+08:00\"\n[model]\nname = \"scripted\"\n[sleep]\nidle_minutes = 0\n\n[telegram]\nenabled = {external_mode}\ntoken = \"{TOKEN}\"\napi_base = \"{}\"\nallowed_users = [{USER}]\n",
                api.base
            ),
        )
        .unwrap();

        let idle_model = Arc::new(ClosureModel(|_: &LlmRequest| {
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: "ok".into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }));

        // In `external_mode`, launch a REAL standalone `Host::Cli` holding `telegram.lock` first!
        let cli_handle = if external_mode {
            let cli_config = Config::load(&config_path, false).unwrap();
            let cli_store = Arc::new(SqliteTapeStore::open(temp.0.join("transcripts.db")).unwrap());
            let cli_memory = Memory::open(temp.0.join("memory")).unwrap();
            let cli_skills = Skills::open(
                SkillsConfig {
                    dir: temp.0.join("skills"),
                    records: temp.0.join("skills.json"),
                    git: "git".into(),
                },
                idle_model.clone(),
            )
            .unwrap();
            let cli_owners = Arc::new(Owners::new(None, None));
            let cli_app = Arc::new(
                App::new(
                    idle_model.clone(),
                    idle_model.clone(),
                    cli_store,
                    cli_memory,
                    AppSettings {
                        data_dir: temp.0.clone(),
                        context_tokens: 100_000,
                        compact_model: idle_model.clone(),
                        compact_timeout: Duration::from_secs(60),
                        max_steps: Some(20),
                        persona: String::new(),
                        live: cli_config.live,
                        claude_code: None,
                        shell_approval: None,
                        configured_default: None,
                        claude_code_approval: None,
                        codex: None,
                        codex_approval: None,
                        dsh: None,
                        dsh_approval: None,
                        layerfs: None,
                        files: None,
                        file_delivery: None,
                        shell: None,
                        mcp: None,
                        skills: cli_skills,
                        home: Some(home.clone()),
                        ask: Some(cli_owners.clone()),
                    },
                )
                .unwrap(),
            );
            cli_owners.bind_app(&cli_app);
            let cli_channels = Channels::new(
                cli_app,
                cli_owners,
                Host::Cli,
                temp.0.clone(),
                config_path.clone(),
                cli_config.telegram,
            )
            .with_processes(no_processes);
            let before_updates = api.matching("getUpdates", |_| true);
            let (stop_cli, cli_stopped) = oneshot::channel();
            let task = tokio::spawn(async move {
                cli_channels
                    .run_cli(async {
                        let _ = cli_stopped.await;
                    })
                    .await
            });
            time::timeout(TIMEOUT, async {
                while api.matching("getUpdates", |_| true) <= before_updates {
                    time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("CLI must hold telegram.lock before Desktop starts");
            Some((stop_cli, task))
        } else {
            None
        };

        // Recovered task runs shell command #1 (needs approval -> owner grants AllowTopic),
        // then waits on `step2_release` until AFTER the first Desktop message runs `resolve_desktop`,
        // then runs shell command #2 with the SAME command prefix!
        let step1_done = Arc::new(Notify::new());
        let step2_release = Arc::new(Notify::new());
        let out_file = home.join("prebound_out.txt");

        struct PreboundTaskModel {
            step1_done: Arc<Notify>,
            step2_release: Arc<Notify>,
            out_file: String,
        }

        #[async_trait]
        impl Model for PreboundTaskModel {
            async fn complete(
                &self,
                request: &LlmRequest,
                on_delta: &mut (dyn FnMut(Delta) + Send),
            ) -> Result<LlmResponse, BoxError> {
                let is_task_turn = request.messages.iter().any(
                    |m| matches!(m, Message::User(t) if t.contains("恢复的桌面后台写文件任务")),
                );
                let last_user = request
                    .messages
                    .iter()
                    .rev()
                    .find_map(|m| match m {
                        Message::User(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .unwrap_or("");
                if !is_task_turn {
                    if last_user.contains("检验跨身份授权隔离") {
                        let last_is_tool =
                            matches!(request.messages.last(), Some(Message::Tool(_)));
                        if !last_is_tool {
                            return Ok(LlmResponse {
                                message: AssistantMessage {
                                    tool_calls: vec![call(
                                        "shell",
                                        json!({"command": format!("touch {}", self.out_file)}),
                                    )],
                                    ..Default::default()
                                },
                                ..Default::default()
                            });
                        }
                        let text = "授权隔离检验完成。".to_owned();
                        on_delta(Delta::Text(text.clone()));
                        return Ok(LlmResponse {
                            message: AssistantMessage {
                                content: text,
                                ..Default::default()
                            },
                            ..Default::default()
                        });
                    }
                    let text = "首次桌面消息已回复。".to_owned();
                    on_delta(Delta::Text(text.clone()));
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            content: text,
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                let tool_count = request
                    .messages
                    .iter()
                    .filter(|m| matches!(m, Message::Tool(_)))
                    .count();
                match tool_count {
                    0 => Ok(LlmResponse {
                        message: AssistantMessage {
                            tool_calls: vec![call(
                                "shell",
                                json!({"command": format!("touch {}", self.out_file)}),
                            )],
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                    1 => {
                        self.step1_done.notify_one();
                        self.step2_release.notified().await;
                        Ok(LlmResponse {
                            message: AssistantMessage {
                                tool_calls: vec![call(
                                    "shell",
                                    json!({"command": format!("touch {}", self.out_file)}),
                                )],
                                ..Default::default()
                            },
                            ..Default::default()
                        })
                    }
                    _ => Ok(LlmResponse {
                        message: AssistantMessage {
                            content: "两次touch均通过稳定scope完成".into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                }
            }
        }

        let model = Arc::new(PreboundTaskModel {
            step1_done: step1_done.clone(),
            step2_release: step2_release.clone(),
            out_file: out_file.display().to_string(),
        });
        let judge = RecordingJudge::new(|_| "continue".into());

        // Start real Desktop server using the EXACT production `Channels::new` + `Server::serve`
        // (ZERO manual `set_policy` calls!).
        let (desktop, frames) = Desktop::channel();
        let owners = Arc::new(Owners::new(Some(desktop.clone()), None));
        let local = local_policy(&home);
        let shell = Shell::new(
            ShellConfig {
                env: [("HOME".into(), home.display().to_string())].into(),
                home: home.clone(),
                timeout: Duration::from_secs(60),
            },
            Arc::new(crate::shell_prompts::ShellAuthorizer {
                owners: owners.clone(),
                policy: ShellPolicy {
                    local: local.clone(),
                    mode: ApprovalMode::Ask,
                    rules: Default::default(),
                    judge: None,
                    rg_configured: false,
                },
            }),
        );
        let store = Arc::new(SqliteTapeStore::open(temp.0.join("transcripts.db")).unwrap());
        let config = Config::load(&config_path, false).unwrap();
        let status_json = status(&config_path, &config).unwrap();
        let memory = Memory::open(temp.0.join("memory")).unwrap();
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
                model.clone(),
                judge,
                store.clone(),
                memory,
                AppSettings {
                    data_dir: temp.0.clone(),
                    context_tokens: 100_000,
                    compact_model: model,
                    compact_timeout: Duration::from_secs(60),
                    max_steps: Some(20),
                    persona: String::new(),
                    live: config.live,
                    claude_code: None,
                    shell_approval: None,
                    configured_default: None,
                    claude_code_approval: None,
                    codex: None,
                    codex_approval: None,
                    dsh: None,
                    dsh_approval: None,
                    layerfs: None,
                    files: None,
                    file_delivery: Some((owners.clone(), local)),
                    shell: Some(shell),
                    mcp: None,
                    skills,
                    home: Some(home.clone()),
                    ask: Some(owners.clone()),
                },
            )
            .unwrap(),
        );
        owners.bind_app(&app);
        let outbox = Arc::new(RouterOutbox(owners.clone()));
        let channels = Channels::new(
            app.clone(),
            owners.clone(),
            Host::Desktop,
            temp.0.clone(),
            config_path.clone(),
            config.telegram,
        )
        .with_processes(no_processes);
        let server = Arc::new(Server {
            desktop,
            app: app.clone(),
            store: store.clone(),
            status: status_json,
            mcp: None,
            mcp_configured: 0,
            outbox,
            channels,
        });
        let (client_in, server_in) = tokio::io::duplex(262_144);
        let (server_out, client_out) = tokio::io::duplex(262_144);
        let running = tokio::spawn(server.clone().serve(
            BufReader::new(server_in),
            server_out,
            frames,
            pending(),
        ));
        let mut tg_cfg = TelegramConfig::new(TOKEN, HashSet::from([USER]));
        tg_cfg.api_base = api.base.clone();
        let mut h = Harness {
            stdin: tokio::io::split(client_in).1,
            stdout: BufReader::new(tokio::io::split(client_out).0).lines(),
            server,
            owners,
            store,
            tg_client: Client::new(&tg_cfg).unwrap(),
            tg_api: api.clone(),
            tg_online: Arc::new(AtomicBool::new(true)),
            running,
            next_id: 0,
            next_tg_msg: AtomicI64::new(100),
            saved: VecDeque::new(),
        };
        let ready = h.read().await;
        assert_eq!(ready["event"], "ready");

        if external_mode {
            let ext = h
                .find(|f| f["event"] == "channel" && f["state"] == "external")
                .await;
            assert_eq!(ext["holder"]["host"], "cli");
        }

        // CRITICAL CHECK #1: BEFORE any Desktop user message arrives, `sync_auth_scope("desktop")`
        // MUST ALREADY be warmed to `"owner:desktop"` (NOT `"desktop"`)!
        assert_eq!(
            h.server.app.owner_scope.sync_auth_scope(DESKTOP_TAPE),
            "owner:desktop",
            "external_mode={external_mode}: startup must warm owner_scope.bound_cache before tasks run"
        );

        // Recovered background task asks for approval BEFORE any Desktop user message!
        let prompt1 = h.find(|f| f["event"] == "prompt").await;
        let prompt_count = Arc::new(std::sync::atomic::AtomicUsize::new(1));
        h.result(
            "answer",
            Some(json!({"prompt_id": prompt1["prompt_id"], "button": "session"})),
        )
        .await;
        time::timeout(TIMEOUT, step1_done.notified()).await.unwrap();

        // Now send the FIRST Desktop user message (triggers `resolve_desktop`)!
        h.desktop_send("first_desktop_msg", "你好桌面").await;
        h.find(|f| f["event"] == "turn_finished" && f["turn"] == "first_desktop_msg")
            .await;
        assert_eq!(
            h.server.app.owner_scope.sync_auth_scope(DESKTOP_TAPE),
            "owner:desktop",
            "external_mode={external_mode}: resolve_desktop must NOT flip Desktop's auth_scope"
        );

        // Release tool #2 of the SAME background task -> MUST hit the AllowTopic grant with
        // ZERO second prompt!
        step2_release.notify_one();
        let pc = prompt_count.clone();
        let done = h
            .find(move |f| {
                if f["event"] == "prompt" {
                    pc.fetch_add(1, Ordering::SeqCst);
                }
                f["event"] == "message"
                    && f["kind"] == "task"
                    && f["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("两次touch均通过稳定scope完成"))
            })
            .await;
        assert!(done["text"].as_str().unwrap().contains("两次touch"));
        assert_eq!(
            prompt_count.load(Ordering::SeqCst),
            1,
            "external_mode={external_mode}: AllowTopic grant from pre-message recovered task must NOT invalidate after first Desktop message"
        );

        // Also verify cross-identity grant isolation when policy hot-changes via REAL Shell prompts!
        if let Some((stop_cli, cli_task)) = cli_handle {
            stop_cli.send(()).unwrap();
            cli_task.await.unwrap().unwrap();
            h.find(|f| f["event"] == "channel" && f["state"] == "running")
                .await;
            assert_eq!(
                h.server.app.owner_scope.sync_auth_scope(DESKTOP_TAPE),
                format!("owner:tg:{USER}")
            );
            // 1. Grant AllowTopic on topic #1 (`owner`) under shared scope `owner:tg:{USER}`.
            h.desktop_send("grant_shared_1", "检验跨身份授权隔离-1")
                .await;
            let p_shared = h.find(|f| f["event"] == "prompt").await;
            h.result(
                "answer",
                Some(json!({"prompt_id": p_shared["prompt_id"], "button": "session"})),
            )
            .await;
            h.find(|f| f["event"] == "turn_finished" && f["turn"] == "grant_shared_1")
                .await;

            // 2. Hot-switch allowlist to `[third]` -> scopes diverge & old `owner:tg:{USER}`
            //    topic grants MUST NOT carry over!
            let third = USER + 55;
            update_telegram_allowlist(&mut h, &api.base, &[third]).await;
            assert_eq!(
                h.server.app.owner_scope.sync_auth_scope(DESKTOP_TAPE),
                "owner:desktop"
            );
            assert_eq!(
                h.server
                    .app
                    .owner_scope
                    .sync_auth_scope(&format!("telegram:{third}")),
                format!("telegram:{third}")
            );

            // 3. Running the SAME `touch` command again on topic #1 after policy change MUST prompt
            //    again (old `owner:tg:{USER}` grant is invalidated / not reused under `owner:desktop`).
            h.desktop_send("grant_shared_2", "检验跨身份授权隔离-2")
                .await;
            let p_after = h.find(|f| f["event"] == "prompt").await;
            h.result(
                "answer",
                Some(json!({"prompt_id": p_after["prompt_id"], "button": "allow"})),
            )
            .await;
            h.find(|f| f["event"] == "turn_finished" && f["turn"] == "grant_shared_2")
                .await;
        }

        h.close().await;
    }
}

#[tokio::test]
async fn desktop_cross_channel_interjection_while_tg_runs_long_tool_reports_queued_activity_until_absorbed()
 {
    let temp = Temp::new();
    let home = temp.0.join("home");
    fs::create_dir_all(&home).unwrap();
    let updates = Arc::new(Mutex::new(VecDeque::<Value>::new()));
    let updates_handler = updates.clone();
    let next_sent_id = Arc::new(AtomicI64::new(1700));
    let sent_id = next_sent_id.clone();
    let api = Arc::new(
        BotApi::start(move |call| {
            Some(match call.method.as_str() {
                "getUpdates" => {
                    let mut q = updates_handler.lock().unwrap();
                    let batch: Vec<Value> = q.drain(..).collect();
                    BotReply::ok(json!(batch))
                }
                "sendMessage" | "sendDocument" | "sendPhoto" => {
                    let id = sent_id.fetch_add(1, Ordering::SeqCst);
                    BotReply::ok(json!({"message_id": id}))
                }
                _ => BotReply::normal(call),
            })
        })
        .await,
    );

    let step1_entered = Arc::new(Notify::new());
    let step1_release = Arc::new(Notify::new());
    let step2_entered = Arc::new(Notify::new());
    let step2_release = Arc::new(Notify::new());

    struct InterjectActivityModel {
        step1_entered: Arc<Notify>,
        step1_release: Arc<Notify>,
        step2_entered: Arc<Notify>,
        step2_release: Arc<Notify>,
    }

    #[async_trait]
    impl Model for InterjectActivityModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let has_tool = request
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool(_)));
            let all_users: String = request
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");

            if all_users.contains("TG长工具任务") && !has_tool {
                self.step1_entered.notify_one();
                self.step1_release.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call("task_list", json!({}))],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if all_users.contains("桌面插话补充") {
                if !all_users.contains("同端桌面二次插话") {
                    self.step2_entered.notify_one();
                    self.step2_release.notified().await;
                }
                let text = "已吸收桌面插话并回复。".to_owned();
                on_delta(Delta::Text(text.clone()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text,
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            let text = "初始化完成。".to_owned();
            on_delta(Delta::Text(text.clone()));
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: text,
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model = Arc::new(InterjectActivityModel {
        step1_entered: step1_entered.clone(),
        step1_release: step1_release.clone(),
        step2_entered: step2_entered.clone(),
        step2_release: step2_release.clone(),
    });
    let judge = RecordingJudge::new(|_| "continue".into());

    let mut h = Harness::start_hosted(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // 1. Seed OWNER_SPACE topic #1 on Telegram.
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(1, USER, USER, 6001, "先开个共享话题", None));
    h.wait_tg_sent_count(1).await;
    h.wait_all_idle().await;

    // 2. Start a Telegram turn on Topic #1 that blocks in step 1 (active_channel = telegram:USER).
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(2, USER, USER, 6002, "TG长工具任务", None));
    time::timeout(TIMEOUT, step1_entered.notified())
        .await
        .unwrap();

    // 3. While TG is running step 1, Desktop interjects on the same topic!
    h.desktop_send("d_interject", "桌面插话补充").await;
    // Wait until Desktop's interjection lands in `running.pending` and triggers an activity update.
    let queued_activity = h
        .find(|f| f["event"] == "activity" && f["queued"] == 1)
        .await;
    assert_eq!(queued_activity["busy"], false);
    assert_eq!(queued_activity["turns"], json!([]));

    // Simulate Desktop UI reload: RPC `state` MUST report `queued: 1` (NOT idle!)!
    let state_while_pending = h.result("state", None).await;
    assert_eq!(
        state_while_pending["queued"], 1,
        "reloaded Desktop state must report unabsorbed cross-channel interjection as queued: {state_while_pending}"
    );
    assert_eq!(state_while_pending["busy"], false);
    assert_eq!(state_while_pending["turns"], json!([]));

    // 4. Release TG step 1 -> tool executes -> TurnDelivery::interjection absorbs `d_interject`
    //    before step 2 and switches active_channel to `desktop`!
    step1_release.notify_one();
    time::timeout(TIMEOUT, step2_entered.notified())
        .await
        .unwrap();
    let started = h
        .find(|f| f["event"] == "turn_started" && f["turn"] == "d_interject")
        .await;
    assert_eq!(started["turn"], "d_interject");

    let state_after_absorb = h.result("state", None).await;
    assert_eq!(
        state_after_absorb["busy"], true,
        "after absorption, Desktop state must report busy: {state_after_absorb}"
    );
    assert_eq!(
        state_after_absorb["queued"], 0,
        "after absorption, queued must return to 0: {state_after_absorb}"
    );
    assert_eq!(state_after_absorb["turns"], json!(["d_interject"]));

    // 5. Preserve #134 same-channel interjection semantics: a second Desktop interjection while
    //    `active_channel == desktop` emits `interjected` immediately and MUST keep `queued == 0`!
    h.desktop_send("d_same", "同端桌面二次插话").await;
    let interjected = h
        .find(|f| f["event"] == "interjected" && f["message_id"] == "d_same")
        .await;
    assert_eq!(interjected["turn"], "d_interject");
    let state_same_channel = h.result("state", None).await;
    assert_eq!(state_same_channel["busy"], true);
    assert_eq!(
        state_same_channel["queued"], 0,
        "same-channel Desktop interjection must preserve #134 semantics (queued == 0): {state_same_channel}"
    );
    assert_eq!(state_same_channel["turns"], json!(["d_interject"]));

    // Finish cleanly and confirm Desktop returns to idle.
    step2_release.notify_one();
    let done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d_interject")
        .await;
    assert_eq!(done["text"], "已吸收桌面插话并回复。");
    h.wait_all_idle().await;
    let idle_state = h.result("state", None).await;
    assert_eq!(idle_state["busy"], false);
    assert_eq!(idle_state["queued"], 0);
    assert_eq!(idle_state["turns"], json!([]));

    h.close().await;
}

/// Build a Telegram photo update JSON matching the Bot API `getUpdates` payload.
fn tg_update_photo(
    update_id: i64,
    chat_id: i64,
    user_id: i64,
    message_id: i64,
    file_id: &str,
    caption: &str,
) -> Value {
    let chat_type = if chat_id > 0 { "private" } else { "supergroup" };
    json!({
        "update_id": update_id,
        "message": {
            "message_id": message_id,
            "date": 1_800_000_000,
            "chat": {"id": chat_id, "type": chat_type},
            "from": {"id": user_id, "is_bot": false, "first_name": "User"},
            "caption": caption,
            "photo": [
                {
                    "file_id": file_id,
                    "file_unique_id": format!("u-{file_id}"),
                    "width": 1,
                    "height": 1,
                    "file_size": 67,
                }
            ]
        }
    })
}

/// Blocking synchronization gate safe to call from `BotApi::start` sync handlers inside a
/// multi-threaded Tokio test via `tokio::task::block_in_place`.
struct SyncGate {
    state: Mutex<(bool, bool)>, // (entered, released)
    cvar: std::sync::Condvar,
}

impl SyncGate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((false, false)),
            cvar: std::sync::Condvar::new(),
        })
    }

    fn enter_and_wait(&self) {
        tokio::task::block_in_place(|| {
            let mut guard = self.state.lock().unwrap();
            guard.0 = true;
            self.cvar.notify_all();
            while !guard.1 {
                guard = self.cvar.wait(guard).unwrap();
            }
        });
    }

    async fn wait_entered(&self) {
        time::timeout(TIMEOUT, async {
            loop {
                if self.state.lock().unwrap().0 {
                    return;
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("timed out waiting for SyncGate entry");
    }

    fn release(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.1 = true;
        self.cvar.notify_all();
    }
}

/// Round 3 Blocker 1A regression:
/// A Telegram attachment blocked inside `getFile` while policy demotes `[USER] -> [USER, OTHER]`
/// must NEVER enter `OWNER_SPACE` or leak Desktop secrets; it must cleanly re-route into
/// `USER`'s isolated space. When `[USER] -> [OTHER]` revokes `USER` while `getFile` is blocked,
/// it must drop completely with zero model runs and zero outbound replies while `OTHER` & Desktop
/// continue unaffected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn attachment_getfile_toctou_demotion_isolates_and_revocation_drops_without_owner_leak() {
    let temp = Temp::new();
    let other_user = USER + 501;
    let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
    let demote_gate = SyncGate::new();
    let revoke_gate = SyncGate::new();

    let api = Arc::new(
        BotApi::start({
            let updates = updates.clone();
            let demote_gate = demote_gate.clone();
            let revoke_gate = revoke_gate.clone();
            move |call| match call.method.as_str() {
                "getUpdates" => {
                    let mut batch = Vec::new();
                    let mut q = updates.lock().unwrap();
                    while let Some(u) = q.pop_front() {
                        batch.push(u);
                    }
                    Some(BotReply::ok(json!(batch)))
                }
                "getFile" => {
                    let fid = call.body["file_id"].as_str().unwrap_or("");
                    if fid == "file-demote" {
                        demote_gate.enter_and_wait();
                    } else if fid == "file-revoke" {
                        revoke_gate.enter_and_wait();
                    }
                    Some(BotReply::ok(json!({
                        "file_id": fid,
                        "file_unique_id": format!("u-{fid}"),
                        "file_path": format!("photos/{fid}.png"),
                        "file_size": 67,
                    })))
                }
                "download" => Some(BotReply {
                    status: "200 OK",
                    body: json!(PNG_BASE64),
                }),
                "sendMessage" => {
                    static NEXT_ID: AtomicI64 = AtomicI64::new(4100);
                    Some(BotReply::ok(json!({
                        "message_id": NEXT_ID.fetch_add(1, Ordering::Relaxed)
                    })))
                }
                _ => Some(BotReply::normal(call)),
            }
        })
        .await,
    );

    let seen_prompts: Arc<Mutex<Vec<(String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let model = Arc::new(ClosureModel({
        let seen_prompts = seen_prompts.clone();
        move |req: &LlmRequest| {
            let mut joined = req.system.clone();
            let mut last_user = String::new();
            for msg in &req.messages {
                match msg {
                    Message::User(t) => {
                        joined.push('\n');
                        joined.push_str(t);
                        last_user = t.clone();
                    }
                    Message::Assistant(a) => {
                        joined.push('\n');
                        joined.push_str(&a.content);
                    }
                    Message::Tool(r) => {
                        joined.push('\n');
                        joined.push_str(&r.content);
                    }
                    Message::System(s) => {
                        joined.push('\n');
                        joined.push_str(s);
                    }
                }
            }
            let saw_secret = joined.contains("DESKTOP_TOP_SECRET_ALPHA_99");
            seen_prompts
                .lock()
                .unwrap()
                .push((last_user.clone(), saw_secret));
            let reply = if saw_secret {
                format!("SECRET_ECHO:DESKTOP_TOP_SECRET_ALPHA_99 for {last_user}")
            } else {
                format!("ISOLATED_OK:{last_user}")
            };
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: reply,
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }));
    let judge = RecordingJudge::new(|_| "continue".into());

    let mut h = Harness::start_hosted(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // Seed Desktop private secret in OWNER_SPACE.
    h.desktop_send("d_secret", "记住机密 DESKTOP_TOP_SECRET_ALPHA_99")
        .await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_secret")
        .await;
    h.wait_all_idle().await;

    // Part A: USER sends photo attachment; getFile blocks while policy demotes [USER] -> [USER, OTHER].
    updates.lock().unwrap().push_back(tg_update_photo(
        1,
        USER,
        USER,
        7001,
        "file-demote",
        "分析降级附件",
    ));
    demote_gate.wait_entered().await;

    let rev1 = h.result("channels", None).await["revision"].clone();
    h.result(
        "channel_update",
        Some(json!({
            "name": "telegram",
            "revision": rev1,
            "enabled": true,
            "settings": {
                "token": TOKEN,
                "allowed_users": [USER, other_user],
                "api_base": api.base,
            }
        })),
    )
    .await;
    demote_gate.release();

    // Wait for USER's isolated reply.
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(USER)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("ISOLATED_OK"))
    })
    .await;
    h.wait_all_idle().await;

    // Verify ZERO secret leaked to USER and OWNER_SPACE ledger never recorded message 7001.
    for call in api.records("sendMessage") {
        if call.body["chat_id"] == json!(USER) {
            let text = call.body["text"].as_str().unwrap_or("");
            assert!(
                !text.contains("DESKTOP_TOP_SECRET_ALPHA_99"),
                "demoted USER attachment leaked Desktop secret: {text}"
            );
        }
    }
    assert!(
        !h.server
            .app
            .topics
            .is_message_handled_in(OWNER_SPACE, &format!("telegram:{USER}"), "7001")
            .await
            .unwrap(),
        "demoted attachment message must NOT be recorded in OWNER_SPACE"
    );
    let demote_seen: Vec<_> = seen_prompts
        .lock()
        .unwrap()
        .iter()
        .filter(|(u, _)| u.contains("分析降级附件"))
        .cloned()
        .collect();
    assert_eq!(demote_seen.len(), 1);
    assert!(
        !demote_seen[0].1,
        "model handling demoted attachment must NOT receive OWNER_SPACE Desktop secret"
    );

    // Part B: Restore single-owner [USER], then send photo attachment that blocks in getFile
    // while policy revokes [USER] -> [OTHER]!
    let rev2 = h.result("channels", None).await["revision"].clone();
    h.result(
        "channel_update",
        Some(json!({
            "name": "telegram",
            "revision": rev2,
            "enabled": true,
            "settings": {
                "token": TOKEN,
                "allowed_users": [USER],
                "api_base": api.base,
            }
        })),
    )
    .await;
    let tg_sent_before_revoke = api
        .records("sendMessage")
        .iter()
        .filter(|c| c.body["chat_id"] == json!(USER))
        .count();

    updates.lock().unwrap().push_back(tg_update_photo(
        2,
        USER,
        USER,
        7002,
        "file-revoke",
        "撤销中附件",
    ));
    revoke_gate.wait_entered().await;

    let rev3 = h.result("channels", None).await["revision"].clone();
    h.result(
        "channel_update",
        Some(json!({
            "name": "telegram",
            "revision": rev3,
            "enabled": true,
            "settings": {
                "token": TOKEN,
                "allowed_users": [other_user],
                "api_base": api.base,
            }
        })),
    )
    .await;
    revoke_gate.release();

    // Verify OTHER works normally while revoked USER gets ZERO model calls & ZERO outbound sends.
    updates.lock().unwrap().push_back(tg_update_msg(
        3,
        other_user,
        other_user,
        8001,
        "合法其他用户消息",
        None,
    ));
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(other_user)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("合法其他用户消息"))
    })
    .await;
    h.wait_all_idle().await;

    assert!(
        seen_prompts
            .lock()
            .unwrap()
            .iter()
            .all(|(u, _)| !u.contains("撤销中附件")),
        "revoked attachment must NEVER reach the model"
    );
    let tg_sent_after_revoke = api
        .records("sendMessage")
        .iter()
        .filter(|c| c.body["chat_id"] == json!(USER))
        .count();
    assert_eq!(
        tg_sent_after_revoke, tg_sent_before_revoke,
        "revoked USER must receive ZERO outbound messages (not even errors)"
    );

    // Desktop remains fully intact in OWNER_SPACE.
    h.desktop_send("d_after", "桌面仍可访问机密").await;
    let d_done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d_after")
        .await;
    assert!(
        d_done["text"]
            .as_str()
            .unwrap_or("")
            .contains("DESKTOP_TOP_SECRET_ALPHA_99")
    );

    h.close().await;
}

/// Round 3 Blocker 1B regression (Demotion under `route_lock` contention):
/// While Desktop's routing judge holds `OWNER_SPACE`'s `route_lock` and `USER` has an in-flight
/// `OWNER_SPACE` turn attempting `reply` tool + final reply, `channel_update([USER, OTHER])` must:
/// 1. Complete immediately WITHOUT blocking on `route_lock`;
/// 2. Immediately abort `USER`'s `OWNER_SPACE` turn so ZERO `reply` tool or final text leaks occur;
/// 3. Keep Desktop's in-progress routing & turn and `OTHER`'s legitimate chat completely intact.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn route_lock_contended_during_demotion_aborts_owner_turn_and_blocks_reply_and_final_leak() {
    let temp = Temp::new();
    let other_user = USER + 502;
    let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
    let api = Arc::new(
        BotApi::start({
            let updates = updates.clone();
            move |call| match call.method.as_str() {
                "getUpdates" => {
                    let mut batch = Vec::new();
                    let mut q = updates.lock().unwrap();
                    while let Some(u) = q.pop_front() {
                        batch.push(u);
                    }
                    Some(BotReply::ok(json!(batch)))
                }
                "sendMessage" => {
                    static NEXT_ID: AtomicI64 = AtomicI64::new(4200);
                    Some(BotReply::ok(json!({
                        "message_id": NEXT_ID.fetch_add(1, Ordering::Relaxed)
                    })))
                }
                _ => Some(BotReply::normal(call)),
            }
        })
        .await,
    );

    let tg_turn_entered = Arc::new(Notify::new());
    let tg_turn_release = Arc::new(Notify::new());
    let judge_entered = Arc::new(Notify::new());
    let judge_release = Arc::new(Notify::new());

    struct ContendedDemoteModel {
        tg_turn_entered: Arc<Notify>,
        tg_turn_release: Arc<Notify>,
    }

    #[async_trait]
    impl Model for ContendedDemoteModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let last_user = request
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .unwrap_or("");
            let has_tool_result = request
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool(_)));

            if last_user.contains("在途读取机密") {
                if !has_tool_result {
                    self.tg_turn_entered.notify_one();
                    self.tg_turn_release.notified().await;
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            tool_calls: vec![call(
                                "reply",
                                json!({"text": "LEAK_VIA_REPLY:OWNER_SECRET_BRAVO_77"}),
                            )],
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                let text = "LEAK_VIA_FINAL:OWNER_SECRET_BRAVO_77".to_owned();
                on_delta(Delta::Text(text.clone()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text,
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }

            let text = format!("OK:{last_user}");
            on_delta(Delta::Text(text.clone()));
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: text,
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    struct BlockingJudge {
        judge_entered: Arc<Notify>,
        judge_release: Arc<Notify>,
    }

    #[async_trait]
    impl Model for BlockingJudge {
        async fn complete(
            &self,
            request: &LlmRequest,
            _on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            if request.system.starts_with("Give this topic a title") {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "日常对话".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            let input = judge_input(request);
            if input.contains("桌面占锁路由消息") {
                self.judge_entered.notify_one();
                self.judge_release.notified().await;
            }
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: "continue".into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let mut h = Harness::start_hosted(
        &temp,
        Arc::new(ContendedDemoteModel {
            tg_turn_entered: tg_turn_entered.clone(),
            tg_turn_release: tg_turn_release.clone(),
        }),
        Arc::new(BlockingJudge {
            judge_entered: judge_entered.clone(),
            judge_release: judge_release.clone(),
        }),
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // 1. Seed Desktop secret in OWNER_SPACE Topic #1.
    h.desktop_send("d_seed", "保存机密 OWNER_SECRET_BRAVO_77")
        .await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_seed")
        .await;
    h.wait_all_idle().await;

    // 2. USER starts an in-flight OWNER_SPACE turn blocked in step 1 (will try `reply` + final text).
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(1, USER, USER, 7101, "在途读取机密", None));
    time::timeout(TIMEOUT, tg_turn_entered.notified())
        .await
        .unwrap();

    // 3. Desktop sends a message whose routing judge blocks WHILE HOLDING OWNER_SPACE's `route_lock`.
    let _send_req = h.desktop_send_fire("d_hold_lock", "桌面占锁路由消息").await;
    time::timeout(TIMEOUT, judge_entered.notified())
        .await
        .unwrap();

    // 4. While Desktop STILL holds OWNER_SPACE's `route_lock`, demote [USER] -> [USER, OTHER]!
    let rev = h.result("channels", None).await["revision"].clone();
    time::timeout(
        Duration::from_secs(2),
        h.result(
            "channel_update",
            Some(json!({
                "name": "telegram",
                "revision": rev,
                "enabled": true,
                "settings": {
                    "token": TOKEN,
                    "allowed_users": [USER, other_user],
                    "api_base": api.base,
                }
            })),
        ),
    )
    .await
    .expect("channel_update MUST NOT block on OWNER_SPACE route_lock");

    // 5. Release USER's model gate (if not already aborted) and verify ZERO leak to USER!
    tg_turn_release.notify_one();
    // Wait briefly so any bug that failed to cancel/block would surface immediately.
    time::sleep(Duration::from_millis(120)).await;
    for call in api.records("sendMessage") {
        if call.body["chat_id"] == json!(USER) {
            let text = call.body["text"].as_str().unwrap_or("");
            assert!(
                !text.contains("OWNER_SECRET_BRAVO_77")
                    && !text.contains("LEAK_VIA_REPLY")
                    && !text.contains("LEAK_VIA_FINAL"),
                "demoted USER received leaked OWNER_SPACE output while route_lock was contended: {text}"
            );
        }
    }

    // 6. Release Desktop's routing judge -> Desktop's turn completes normally!
    judge_release.notify_one();
    let d_done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d_hold_lock")
        .await;
    assert_eq!(d_done["text"], "OK:桌面占锁路由消息");
    assert_eq!(d_done["cancelled"], false);

    // 7. OTHER chats normally (never cancelled by USER's demotion).
    updates.lock().unwrap().push_back(tg_update_msg(
        2,
        other_user,
        other_user,
        8101,
        "OTHER正常对话",
        None,
    ));
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(other_user)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("OK:OTHER正常对话"))
    })
    .await;
    h.wait_all_idle().await;

    // Final check: USER still has ZERO leaked messages.
    assert!(
        api.records("sendMessage")
            .iter()
            .filter(|c| c.body["chat_id"] == json!(USER))
            .all(|c| !c.body["text"]
                .as_str()
                .unwrap_or("")
                .contains("OWNER_SECRET_BRAVO_77")),
        "demoted USER must NEVER receive OWNER_SPACE secrets"
    );

    h.close().await;
}

/// Round 3 Blocker 1C regression (Revocation & Disable under `route_lock` contention + default
/// `ApprovalMode::Auto`):
/// 1. Under default `ApprovalMode::Auto`, `write_file` inside `$HOME` executes automatically before
///    revocation (baseline check).
/// 2. When `[USER] -> [OTHER]` revokes `USER` while Desktop holds `OWNER_SPACE`'s `route_lock`,
///    `channel_update` completes immediately, aborts `USER`'s in-flight Auto-mode turn BEFORE
///    `write_file` can create any file on disk, stops `USER`'s running background task on
///    `OWNER_SPACE`, and keeps Desktop & `OTHER` unaffected.
/// 3. When Telegram is disabled (`enabled: true -> false`) while `route_lock` is held,
///    `channel_update` completes immediately (not stalled 10s in `drain_prefix`) and prevents any
///    post-disable Auto-mode local `write_file` execution.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn route_lock_contended_during_revocation_and_disable_blocks_auto_local_tools_and_stops_tasks()
 {
    let temp = Temp::new();
    let other_user = USER + 503;
    let home = temp.0.join("home");
    fs::create_dir_all(&home).unwrap();
    let baseline_file = home.join("baseline_auto.txt");
    let revoke_file = home.join("auto_revoked_should_not_exist.txt");
    let disable_file = home.join("auto_disabled_should_not_exist.txt");

    let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
    let api = Arc::new(
        BotApi::start({
            let updates = updates.clone();
            move |call| match call.method.as_str() {
                "getUpdates" => {
                    let mut batch = Vec::new();
                    let mut q = updates.lock().unwrap();
                    while let Some(u) = q.pop_front() {
                        batch.push(u);
                    }
                    Some(BotReply::ok(json!(batch)))
                }
                "sendMessage" => {
                    static NEXT_ID: AtomicI64 = AtomicI64::new(4300);
                    Some(BotReply::ok(json!({
                        "message_id": NEXT_ID.fetch_add(1, Ordering::Relaxed)
                    })))
                }
                _ => Some(BotReply::normal(call)),
            }
        })
        .await,
    );

    let revoke_turn_entered = Arc::new(Notify::new());
    let revoke_turn_release = Arc::new(Notify::new());
    let disable_turn_entered = Arc::new(Notify::new());
    let disable_turn_release = Arc::new(Notify::new());
    let bg_task_started = Arc::new(Notify::new());
    let bg_task_release = Arc::new(Notify::new());
    let judge_entered = Arc::new(Notify::new());
    let judge_release = Arc::new(Notify::new());

    struct AutoLocalToolModel {
        baseline_path: String,
        revoke_path: String,
        disable_path: String,
        revoke_turn_entered: Arc<Notify>,
        revoke_turn_release: Arc<Notify>,
        disable_turn_entered: Arc<Notify>,
        disable_turn_release: Arc<Notify>,
        bg_task_started: Arc<Notify>,
        bg_task_release: Arc<Notify>,
    }

    #[async_trait]
    impl Model for AutoLocalToolModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let last_user = request
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .unwrap_or("");
            let has_tool_result = request
                .messages
                .iter()
                .any(|m| matches!(m, Message::Tool(_)));

            // Background task run: wait indefinitely until cancelled by reconcile().
            if last_user.contains("BG_REVOKE_TASK_SENTINEL") {
                self.bg_task_started.notify_one();
                self.bg_task_release.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "BG_DONE".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }

            if last_user.contains("先测基线自动写入") {
                if !has_tool_result {
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            tool_calls: vec![
                                call(
                                    "file_write",
                                    json!({"path": self.baseline_path, "content": "baseline-ok"}),
                                ),
                                call("task_create", json!({"prompt": "BG_REVOKE_TASK_SENTINEL"})),
                            ],
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                let text = "基线写入与后台任务已启动".to_owned();
                on_delta(Delta::Text(text.clone()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text,
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }

            if last_user.contains("撤销前在途自动写入") {
                if !has_tool_result {
                    self.revoke_turn_entered.notify_one();
                    self.revoke_turn_release.notified().await;
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            tool_calls: vec![call(
                                "file_write",
                                json!({"path": self.revoke_path, "content": "SHOULD_NOT_WRITE"}),
                            )],
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                let text = "不应到达".to_owned();
                on_delta(Delta::Text(text.clone()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text,
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }

            if last_user.contains("停用前在途自动写入") {
                if !has_tool_result {
                    self.disable_turn_entered.notify_one();
                    self.disable_turn_release.notified().await;
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            tool_calls: vec![call(
                                "file_write",
                                json!({"path": self.disable_path, "content": "SHOULD_NOT_WRITE"}),
                            )],
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                let text = "不应到达".to_owned();
                on_delta(Delta::Text(text.clone()));
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: text,
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }

            let text = format!("OK:{last_user}");
            on_delta(Delta::Text(text.clone()));
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: text,
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    struct BlockingJudge {
        judge_entered: Arc<Notify>,
        judge_release: Arc<Notify>,
    }

    #[async_trait]
    impl Model for BlockingJudge {
        async fn complete(
            &self,
            request: &LlmRequest,
            _on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            if request.system.starts_with("Give this topic a title") {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "日常对话".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            let input = judge_input(request);
            if input.contains("桌面占锁") {
                self.judge_entered.notify_one();
                self.judge_release.notified().await;
            }
            let decision = if input.contains("撤销前在途自动写入")
                || input.contains("停用前在途自动写入")
            {
                "new"
            } else {
                "continue"
            };
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: decision.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model: Arc<dyn Model> = Arc::new(AutoLocalToolModel {
        baseline_path: baseline_file.display().to_string(),
        revoke_path: revoke_file.display().to_string(),
        disable_path: disable_file.display().to_string(),
        revoke_turn_entered: revoke_turn_entered.clone(),
        revoke_turn_release: revoke_turn_release.clone(),
        disable_turn_entered: disable_turn_entered.clone(),
        disable_turn_release: disable_turn_release.clone(),
        bg_task_started: bg_task_started.clone(),
        bg_task_release: bg_task_release.clone(),
    });
    let judge: Arc<dyn Model> = Arc::new(BlockingJudge {
        judge_entered: judge_entered.clone(),
        judge_release: judge_release.clone(),
    });
    let mut h = Harness::start_hosted_custom(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
        true,
        no_processes,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // 1. Baseline: verify `write_file` under ApprovalMode::Auto DOES execute before revocation,
    //    and background task starts running on OWNER_SPACE.
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(1, USER, USER, 7201, "先测基线自动写入", None));
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(USER)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("基线写入与后台任务已启动"))
    })
    .await;
    assert_eq!(
        fs::read_to_string(&baseline_file).unwrap(),
        "baseline-ok",
        "baseline ApprovalMode::Auto write_file must succeed before revocation"
    );
    time::timeout(TIMEOUT, bg_task_started.notified())
        .await
        .unwrap();
    assert_eq!(h.server.app.live.running_tasks().len(), 1);
    h.wait_all_idle().await;

    // 2. Part A: USER starts an in-flight Auto-mode turn; Desktop holds OWNER_SPACE `route_lock`;
    //    revocation `[USER] -> [OTHER]` runs while `route_lock` is STILL HELD!
    let tg_sent_before_revoke = api
        .records("sendMessage")
        .iter()
        .filter(|c| c.body["chat_id"] == json!(USER))
        .count();
    updates.lock().unwrap().push_back(tg_update_msg(
        2,
        USER,
        USER,
        7202,
        "撤销前在途自动写入",
        None,
    ));
    time::timeout(TIMEOUT, revoke_turn_entered.notified())
        .await
        .unwrap();
    let _send_lock_1 = h.desktop_send_fire("d_lock_1", "桌面占锁一").await;
    time::timeout(TIMEOUT, judge_entered.notified())
        .await
        .unwrap();

    let rev1 = h.result("channels", None).await["revision"].clone();
    time::timeout(
        Duration::from_secs(2),
        h.result(
            "channel_update",
            Some(json!({
                "name": "telegram",
                "revision": rev1,
                "enabled": true,
                "settings": {
                    "token": TOKEN,
                    "allowed_users": [other_user],
                    "api_base": api.base,
                }
            })),
        ),
    )
    .await
    .expect("revocation channel_update MUST NOT block on OWNER_SPACE route_lock");

    // Running background task owned by revoked USER must have been stopped immediately!
    assert!(
        h.server.app.live.running_tasks().is_empty(),
        "revoked USER's background task must be stopped immediately by reconcile()"
    );
    revoke_turn_release.notify_one();
    time::sleep(Duration::from_millis(120)).await;
    assert!(
        !revoke_file.exists(),
        "revoked in-flight ApprovalMode::Auto turn MUST NOT execute write_file on disk"
    );
    assert_eq!(
        api.records("sendMessage")
            .iter()
            .filter(|c| c.body["chat_id"] == json!(USER))
            .count(),
        tg_sent_before_revoke,
        "revoked USER must receive ZERO outbound messages"
    );

    // Desktop & OTHER continue cleanly!
    judge_release.notify_one();
    let d1 = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d_lock_1")
        .await;
    assert_eq!(d1["text"], "OK:桌面占锁一");
    updates.lock().unwrap().push_back(tg_update_msg(
        3,
        other_user,
        other_user,
        8201,
        "OTHER存活检查",
        None,
    ));
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(other_user)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("OK:OTHER存活检查"))
    })
    .await;
    h.wait_all_idle().await;

    // 3. Part B: Re-enable [USER], start an Auto-mode turn, hold Desktop `route_lock`, then
    //    DISABLE Telegram (`enabled: false`) -> must abort immediately (NOT wait 10s in drain_prefix)
    //    and prevent local `write_file`!
    let rev2 = h.result("channels", None).await["revision"].clone();
    h.result(
        "channel_update",
        Some(json!({
            "name": "telegram",
            "revision": rev2,
            "enabled": true,
            "settings": {
                "token": TOKEN,
                "allowed_users": [USER],
                "api_base": api.base,
            }
        })),
    )
    .await;
    updates.lock().unwrap().push_back(tg_update_msg(
        4,
        USER,
        USER,
        7203,
        "停用前在途自动写入",
        None,
    ));
    time::timeout(TIMEOUT, disable_turn_entered.notified())
        .await
        .unwrap();
    let _send_lock_2 = h.desktop_send_fire("d_lock_2", "桌面占锁二").await;
    time::timeout(TIMEOUT, judge_entered.notified())
        .await
        .unwrap();

    let rev3 = h.result("channels", None).await["revision"].clone();
    time::timeout(
        Duration::from_secs(2),
        h.result(
            "channel_update",
            Some(json!({
                "name": "telegram",
                "revision": rev3,
                "enabled": false,
                "settings": {
                    "token": TOKEN,
                    "allowed_users": [USER],
                    "api_base": api.base,
                }
            })),
        ),
    )
    .await
    .expect(
        "disabling Telegram MUST abort immediately without blocking on route_lock or 10s drain",
    );

    disable_turn_release.notify_one();
    time::sleep(Duration::from_millis(120)).await;
    assert!(
        !disable_file.exists(),
        "disabled Telegram in-flight ApprovalMode::Auto turn MUST NOT execute write_file on disk"
    );

    judge_release.notify_one();
    let d2 = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d_lock_2")
        .await;
    assert_eq!(d2["text"], "OK:桌面占锁二");
    h.wait_all_idle().await;
    h.close().await;
}

/// Round 3 Blocker 2 regression:
/// 1. When Telegram `open_clarification` fails to send its prompt (Bot API error), ZERO
///    `PendingClarification` may be persisted so subsequent Desktop `"取消"` / normal messages are
///    NEVER hijacked by an unseen clarification.
/// 2. After Bot API recovers, retrying/redelivering the exact same Telegram `message_id` is NOT
///    swallowed by dedup; it delivers the prompt, persists `PendingClarification`, and resolves on `"1"`.
/// 3. If policy demotes `[USER] -> [USER, OTHER]` while Telegram clarification `sendMessage` is
///    in-flight, ZERO ghost `PendingClarification` may be persisted in `OWNER_SPACE`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn telegram_clarification_send_failure_leaves_no_ghost_state_allows_desktop_and_retries_cleanly()
 {
    let temp = Temp::new();
    let other_user = USER + 504;
    let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
    let fail_send = Arc::new(AtomicBool::new(false));
    let block_clar_send = Arc::new(AtomicBool::new(false));
    let clar_send_gate = SyncGate::new();

    let api = Arc::new(
        BotApi::start({
            let updates = updates.clone();
            let fail_send = fail_send.clone();
            let block_clar_send = block_clar_send.clone();
            let clar_send_gate = clar_send_gate.clone();
            move |call| match call.method.as_str() {
                "getUpdates" => {
                    let mut batch = Vec::new();
                    let mut q = updates.lock().unwrap();
                    while let Some(u) = q.pop_front() {
                        batch.push(u);
                    }
                    Some(BotReply::ok(json!(batch)))
                }
                "sendMessage" => {
                    if fail_send.load(Ordering::SeqCst) {
                        return Some(BotReply {
                            status: "500 Internal Server Error",
                            body: json!({"ok": false, "description": "simulated send failure"}),
                        });
                    }
                    if block_clar_send.load(Ordering::SeqCst)
                        && call.body["text"].as_str().is_some_and(|t| t.contains("1."))
                    {
                        clar_send_gate.enter_and_wait();
                    }
                    static NEXT_ID: AtomicI64 = AtomicI64::new(4400);
                    Some(BotReply::ok(json!({
                        "message_id": NEXT_ID.fetch_add(1, Ordering::Relaxed)
                    })))
                }
                _ => Some(BotReply::normal(call)),
            }
        })
        .await,
    );

    let model = Arc::new(ClosureModel(|req: &LlmRequest| {
        let last_user = req
            .messages
            .iter()
            .rev()
            .find_map(|m| match m {
                Message::User(t) => Some(t.as_str()),
                _ => None,
            })
            .unwrap_or("");
        Ok(LlmResponse {
            message: AssistantMessage {
                content: format!("MODEL_REPLY:{last_user}"),
                ..Default::default()
            },
            ..Default::default()
        })
    }));
    let judge = RecordingJudge::new(|req| {
        let input = judge_input(req);
        if req.system.contains("previously asked the owner to clarify") {
            if input.contains('1') {
                "1".into()
            } else {
                "unrelated".into()
            }
        } else if input.contains("帮我改一下") {
            "ambiguous 1,2".into()
        } else if input.contains("新建二号") {
            "new".into()
        } else {
            "continue".into()
        }
    });

    let mut h = Harness::start_hosted(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // Seed two active topics in OWNER_SPACE.
    h.desktop_send("d_t1", "一号工作项目").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_t1")
        .await;
    h.desktop_send("d_t2", "新建二号工作项目").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_t2")
        .await;
    h.wait_all_idle().await;

    // Part A: Fail Telegram sendMessage (HTTP 500) during ambiguous Telegram message `8801`.
    fail_send.store(true, Ordering::SeqCst);
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(1, USER, USER, 8801, "帮我改一下", None));
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(USER)
            && c.body["text"].as_str().is_some_and(|t| t.contains("1."))
    })
    .await;
    // Wait until handler finishes processing the send failure.
    time::sleep(Duration::from_millis(120)).await;
    h.wait_all_idle().await;

    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_none(),
        "failed Telegram clarification send MUST NOT leave a persisted PendingClarification"
    );

    // Desktop immediately sends "取消" -> MUST NOT be hijacked by unseen clarification!
    h.desktop_send("d_cancel_word", "取消").await;
    let d_cancel = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d_cancel_word")
        .await;
    assert_eq!(
        d_cancel["text"], "MODEL_REPLY:取消",
        "Desktop '取消' must reach the normal model instead of being hijacked by a ghost clarification"
    );
    h.wait_all_idle().await;

    // Part B: Bot API recovers -> redeliver exact same Telegram message_id `8801`!
    fail_send.store(false, Ordering::SeqCst);
    let sent_before_retry = api.records("sendMessage").len();
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(2, USER, USER, 8801, "帮我改一下", None));
    time::timeout(TIMEOUT, async {
        loop {
            if api.records("sendMessage").len() > sent_before_retry
                && h.server
                    .app
                    .topics
                    .pending_clarification(OWNER_SPACE)
                    .await
                    .unwrap()
                    .is_some()
            {
                return;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("retried message 8801 must send clarification prompt and persist PendingClarification");
    let pending = h
        .server
        .app
        .topics
        .pending_clarification(OWNER_SPACE)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.original_message_id, "8801");

    // Answer "1" from Telegram -> resolves cleanly!
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(3, USER, USER, 8802, "1", None));
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(USER)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("MODEL_REPLY:") && t.contains("帮我改一下"))
    })
    .await;
    h.wait_all_idle().await;
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_none()
    );

    // Part C: Policy demotion `[USER] -> [USER, OTHER]` while Telegram clarification sendMessage
    // is in-flight -> MUST NOT persist a ghost clarification in OWNER_SPACE!
    block_clar_send.store(true, Ordering::SeqCst);
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(4, USER, USER, 8803, "帮我改一下另一处", None));
    clar_send_gate.wait_entered().await;

    let rev = h.result("channels", None).await["revision"].clone();
    time::timeout(
        Duration::from_secs(2),
        h.result(
            "channel_update",
            Some(json!({
                "name": "telegram",
                "revision": rev,
                "enabled": true,
                "settings": {
                    "token": TOKEN,
                    "allowed_users": [USER, other_user],
                    "api_base": api.base,
                }
            })),
        ),
    )
    .await
    .expect(
        "demotion during in-flight clarification send must complete without blocking on route_lock",
    );
    clar_send_gate.release();
    time::sleep(Duration::from_millis(120)).await;
    h.wait_all_idle().await;

    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_none(),
        "demotion mid-clarification-send MUST leave ZERO ghost PendingClarification in OWNER_SPACE"
    );
    h.desktop_send("d_after_demote_clar", "取消").await;
    let d_after = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d_after_demote_clar")
        .await;
    assert_eq!(d_after["text"], "MODEL_REPLY:取消");

    h.close().await;
}

/// Round 3 Blocker 3 regression:
/// Both `Host::Legacy` and `Host::Cli` `Phase::External` status messages (`detail` and `recent`)
/// must communicate external isolation without exposing topic/topic-switching jargon.
#[tokio::test]
async fn external_phase_legacy_and_cli_wording_never_exposes_topic_jargon() {
    fn legacy_processes() -> std::io::Result<String> {
        Ok("999999 cortana --config relative.toml telegram\n".into())
    }

    // 1. Legacy process detected via process table -> Host::Legacy Phase::External.
    let temp_legacy = Temp::new();
    let api = Arc::new(BotApi::start(|call| Some(BotReply::normal(call))).await);
    let model = Arc::new(ClosureModel(|_: &LlmRequest| {
        Ok(LlmResponse {
            message: AssistantMessage {
                content: "ok".into(),
                ..Default::default()
            },
            ..Default::default()
        })
    }));
    let judge = RecordingJudge::new(|_| "continue".into());
    let mut h_legacy = Harness::start_hosted_custom(
        &temp_legacy,
        model.clone(),
        judge.clone(),
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
        false,
        legacy_processes,
    )
    .await;

    let ext_legacy = h_legacy
        .find(|f| f["event"] == "channel" && f["state"] == "external")
        .await;
    assert_eq!(ext_legacy["holder"]["host"], "legacy");
    let detail_legacy = ext_legacy["detail"].as_str().unwrap();
    assert!(
        detail_legacy.contains("不会与桌面自动续接对话"),
        "expected legacy external isolation phrasing without topic jargon, got: {detail_legacy}"
    );
    assert_no_topic_jargon(detail_legacy, "legacy_external_detail");
    for entry in ext_legacy["recent"].as_array().unwrap() {
        if let Some(text) = entry["text"].as_str() {
            assert_no_topic_jargon(text, "legacy_external_recent");
        }
    }
    h_legacy.close().await;

    // 2. Standalone CLI holding flock lease -> Host::Cli Phase::External.
    let temp_cli = Temp::new();
    let lease_path = temp_cli.0.join("telegram.lock");
    let cli_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&lease_path)
        .unwrap();
    #[cfg(windows)]
    let lease_guard = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(temp_cli.0.join("telegram.lock.guard"))
        .unwrap();
    #[cfg(windows)]
    lease_guard.try_lock().unwrap();
    #[cfg(unix)]
    cli_lock.try_lock().unwrap();
    std::io::Write::write_all(
        &mut &cli_lock,
        serde_json::to_vec(&json!({
            "pid": 888888u32,
            "host": "cli",
            "started_at": 1_800_000_000_000u64,
            "version": env!("CARGO_PKG_VERSION"),
        }))
        .unwrap()
        .as_slice(),
    )
    .unwrap();

    let mut h_cli = Harness::start_hosted(
        &temp_cli,
        model,
        judge,
        api,
        vec![USER],
        false,
        ApprovalMode::Auto,
    )
    .await;
    let ext_cli = h_cli
        .find(|f| f["event"] == "channel" && f["state"] == "external")
        .await;
    assert_eq!(ext_cli["holder"]["host"], "cli");
    let detail_cli = ext_cli["detail"].as_str().unwrap();
    assert!(
        detail_cli.contains("不会与桌面自动续接对话"),
        "expected cli external isolation phrasing without topic jargon, got: {detail_cli}"
    );
    assert_no_topic_jargon(detail_cli, "cli_external_detail");
    for entry in ext_cli["recent"].as_array().unwrap() {
        if let Some(text) = entry["text"].as_str() {
            assert_no_topic_jargon(text, "cli_external_recent");
        }
    }
    h_cli.close().await;
    drop(cli_lock);
}

fn r4_last_user_text(request: &LlmRequest) -> String {
    request
        .messages
        .iter()
        .rev()
        .find_map(|m| match m {
            Message::User(t) => Some(t.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// Round 4 Blocker 1 regression:
/// - Part A (default `ApprovalMode::Auto`): foreground Claude Code `Owners::approve`,
///   `Owners::answer`, and MCP `Ask::ask_in_thread` open blocking Telegram prompts in `OWNER_SPACE`;
///   a legitimate Desktop blocking prompt stays open concurrently. On `[USER] -> [USER, OTHER]`
///   demotion, ALL 3 Telegram blocking prompts retract immediately (removing inline keyboards and
///   resolving to `Deny` / `None` / `Err`), clicking old callbacks grants nothing, while Desktop's
///   legitimate prompt remains alive and succeeds.
/// - Part B (real E2E, zero manual `RunContext`, `ApprovalMode::Ask` + real `shell` + `task_create`):
///   Telegram `USER` starts a real background task in `OWNER_SPACE` that invokes real `shell`
///   (`touch <home>/DEMOTED_BG_SHELL_PWNED`), opening a blocking Telegram approval card; Desktop
///   follows up on Topic #1 moving `last_owner_channel = "desktop"`; real `channel_update`
///   `[USER] -> [USER, OTHER]` retracts the Telegram card immediately and denies `shell` so the
///   marker file is NEVER created even if `USER` clicks the old Allow button, and the task finishes
///   cleanly without leaking to Telegram.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r4_blocker1_demotion_retracts_blocking_claude_mcp_and_bg_ask_shell_prompts() {
    use crate::app::{Ask, SPACE_STATE_KEY};
    use crate::prompt_surface::PromptContext;
    use cortana_claude_code::{
        Approval, Approver, Choice, OwnerWait, Permission, Question, SessionInfo,
    };
    use cortana_core::RunContext;

    // ── Part A: default ApprovalMode::Auto — Claude approve/answer + MCP Ask + Desktop survival ──
    {
        let temp = Temp::new();
        let other_user = USER + 601;
        let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
        let next_msg_id = Arc::new(AtomicI64::new(5100));
        let api = Arc::new(
            BotApi::start({
                let updates = updates.clone();
                let next_msg_id = next_msg_id.clone();
                move |call| match call.method.as_str() {
                    "getUpdates" => {
                        let mut batch = Vec::new();
                        let mut q = updates.lock().unwrap();
                        while let Some(u) = q.pop_front() {
                            batch.push(u);
                        }
                        Some(BotReply::ok(json!(batch)))
                    }
                    "sendMessage" => Some(BotReply::ok(json!({
                        "message_id": next_msg_id.fetch_add(1, Ordering::SeqCst)
                    }))),
                    _ => Some(BotReply::normal(call)),
                }
            })
            .await,
        );

        let model = Arc::new(ClosureModel(|req: &LlmRequest| {
            let last = r4_last_user_text(req);
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: format!("OK:{last}"),
                    ..Default::default()
                },
                ..Default::default()
            })
        }));
        let judge = RecordingJudge::new(|_| "continue".into());
        let mut h = Harness::start_hosted(
            &temp,
            model,
            judge,
            api.clone(),
            vec![USER],
            false,
            ApprovalMode::Auto,
        )
        .await;
        h.find(|f| f["event"] == "channel" && f["state"] == "running")
            .await;

        // Seed OWNER_SPACE topic #1 on Desktop then continue on Telegram USER.
        h.desktop_send("d_seed_b1", "初始化共享话题").await;
        h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_seed_b1")
            .await;
        updates.lock().unwrap().push_back(tg_update_msg(
            1,
            USER,
            USER,
            8101,
            "Telegram 续接",
            None,
        ));
        api.wait("sendMessage", |c| {
            c.body["chat_id"] == json!(USER)
                && c.body["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("OK:Telegram 续接"))
        })
        .await;
        h.wait_all_idle().await;

        let make_run = |origin: &str, thread_tape: &str| RunContext {
            tape: h.server.app.agent.tape(thread_tape),
            run_id: format!("run-{origin}"),
            step: 1,
            state: Arc::new(serde_json::Map::from_iter([
                (cortana_live::ORIGIN.into(), json!(origin)),
                (cortana_live::THREAD.into(), json!(thread_tape)),
                (SPACE_STATE_KEY.into(), json!(OWNER_SPACE)),
            ])),
        };
        let tg_run = make_run(&format!("telegram:{USER}"), OWNER_SPACE);
        let desk_run = make_run(DESKTOP_TAPE, OWNER_SPACE);
        let session = SessionInfo {
            id: "sess-1".into(),
            title: "Audit".into(),
            cwd: temp.0.clone(),
        };
        let perm = Permission {
            tool: "Bash".into(),
            input: json!({"command": "touch /tmp/never"}),
            description: Some("Blocked after demotion".into()),
            blocked_path: None,
            can_always: true,
        };
        let question = Question {
            question: "Pick deployment target?".into(),
            header: "Deploy".into(),
            options: vec![Choice {
                label: "Staging".into(),
                description: "Deploy to staging".into(),
            }],
            multi_select: false,
        };

        let owners = h.owners.clone();
        let approve_tg = {
            let owners = owners.clone();
            let run = tg_run.clone();
            let session = session.clone();
            let perm = perm.clone();
            tokio::spawn(async move {
                owners
                    .approve(
                        &cortana_core::ToolContext {
                            run,
                            call: call("claude_code", json!({})),
                        },
                        &session,
                        &perm,
                        &mut OwnerWait::default(),
                    )
                    .await
            })
        };
        let answer_tg = {
            let owners = owners.clone();
            let run = tg_run.clone();
            let session = session.clone();
            tokio::spawn(async move {
                owners
                    .answer(
                        &cortana_core::ToolContext {
                            run,
                            call: call("claude_code", json!({})),
                        },
                        &session,
                        &question,
                        &mut OwnerWait::default(),
                    )
                    .await
            })
        };
        let ask_mcp_tg = {
            let owners = owners.clone();
            let channel = format!("telegram:{USER}");
            tokio::spawn(async move {
                owners
                    .ask_in_thread(
                        &channel,
                        Some(OWNER_SPACE),
                        "MCP prompt missing arg `team`",
                        &PromptContext::default(),
                    )
                    .await
            })
        };
        // Legitimate Desktop blocking prompt stays open concurrently.
        let approve_desk = {
            let owners = owners.clone();
            let run = desk_run.clone();
            let session = session.clone();
            let perm = perm.clone();
            tokio::spawn(async move {
                owners
                    .approve(
                        &cortana_core::ToolContext {
                            run,
                            call: call("claude_code", json!({})),
                        },
                        &session,
                        &perm,
                        &mut OwnerWait::default(),
                    )
                    .await
            })
        };

        // Wait for all 3 Telegram cards and the 1 Desktop card to open.
        api.wait("sendMessage", |c| {
            c.body["chat_id"] == json!(USER)
                && c.body["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Claude Code 请求使用 Bash"))
        })
        .await;
        api.wait("sendMessage", |c| {
            c.body["chat_id"] == json!(USER)
                && c.body["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Pick deployment target?"))
        })
        .await;
        api.wait("sendMessage", |c| {
            c.body["chat_id"] == json!(USER)
                && c.body["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("MCP prompt missing arg"))
        })
        .await;
        let desk_prompt = h.find(|f| f["event"] == "prompt").await;
        let desk_prompt_id = desk_prompt["prompt_id"].as_str().unwrap().to_owned();

        // Demote [USER] -> [USER, other_user].
        let rev = h.result("channels", None).await["revision"].clone();
        h.result(
            "channel_update",
            Some(json!({
                "name": "telegram",
                "revision": rev,
                "enabled": true,
                "settings": {
                    "token": TOKEN,
                    "allowed_users": [USER, other_user],
                    "api_base": api.base,
                }
            })),
        )
        .await;

        // All 3 Telegram blocking prompts MUST immediately retract & deny/fail!
        let approve_res = time::timeout(Duration::from_secs(2), approve_tg)
            .await
            .expect("blocking Claude approve must wake immediately on demotion")
            .unwrap();
        assert!(
            matches!(approve_res, Approval::Deny(_)),
            "demoted blocking Claude approve MUST return Deny, got: {approve_res:?}"
        );
        let answer_res = time::timeout(Duration::from_secs(2), answer_tg)
            .await
            .expect("blocking Claude answer must wake immediately on demotion")
            .unwrap();
        assert!(
            answer_res.is_none(),
            "demoted blocking Claude answer MUST return None, got: {answer_res:?}"
        );
        let mcp_res = time::timeout(Duration::from_secs(2), ask_mcp_tg)
            .await
            .expect("blocking MCP Ask must wake immediately on demotion")
            .unwrap();
        assert!(
            mcp_res.is_err(),
            "demoted blocking MCP Ask MUST fail, got: {mcp_res:?}"
        );
        api.wait("editMessageReplyMarkup", |c| {
            c.body["chat_id"] == json!(USER)
        })
        .await;

        // Legitimate Desktop blocking prompt MUST still be alive and succeed!
        h.result(
            "answer",
            Some(json!({"prompt_id": desk_prompt_id, "button": "allow"})),
        )
        .await;
        let desk_res = time::timeout(Duration::from_secs(2), approve_desk)
            .await
            .expect("Desktop prompt must remain unaffected")
            .unwrap();
        assert!(
            matches!(desk_res, Approval::Allow),
            "legitimate Desktop approval must still return Allow, got: {desk_res:?}"
        );

        h.close().await;
    }

    // ── Part B: Full E2E probe_c4 (ApprovalMode::Ask real task_create + real shell + Desktop follow-up) ──
    {
        let temp = Temp::new();
        let other_user = USER + 602;
        let home = temp.0.join("home");
        fs::create_dir_all(&home).unwrap();
        let marker_file = home.join("DEMOTED_BG_SHELL_PWNED");

        let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
        let card_msg_id = Arc::new(AtomicI64::new(0));
        let next_msg_id = Arc::new(AtomicI64::new(5200));
        let api = Arc::new(
            BotApi::start({
                let updates = updates.clone();
                let card_msg_id = card_msg_id.clone();
                let next_msg_id = next_msg_id.clone();
                move |call| match call.method.as_str() {
                    "getUpdates" => {
                        let mut batch = Vec::new();
                        let mut q = updates.lock().unwrap();
                        while let Some(u) = q.pop_front() {
                            batch.push(u);
                        }
                        Some(BotReply::ok(json!(batch)))
                    }
                    "sendMessage" => {
                        let id = next_msg_id.fetch_add(1, Ordering::SeqCst);
                        if call.body["text"]
                            .as_str()
                            .is_some_and(|t| t.contains("Shell 命令请求"))
                        {
                            card_msg_id.store(id, Ordering::SeqCst);
                        }
                        Some(BotReply::ok(json!({"message_id": id})))
                    }
                    _ => Some(BotReply::normal(call)),
                }
            })
            .await,
        );

        struct BgAskShellModel {
            marker_path: String,
        }

        #[async_trait]
        impl Model for BgAskShellModel {
            async fn complete(
                &self,
                request: &LlmRequest,
                _: &mut (dyn FnMut(Delta) + Send),
            ) -> Result<LlmResponse, BoxError> {
                let last = r4_last_user_text(request);
                let has_call = |name: &str| {
                    request.messages.iter().any(|m| {
                        matches!(m, Message::Assistant(a) if a.tool_calls.iter().any(|c| c.name == name))
                    })
                };
                if last.contains("启动后台命令") && !has_call("task_create") {
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            tool_calls: vec![ToolCall {
                                id: "tc-bg-ask-1".into(),
                                name: "task_create".into(),
                                arguments: json!({
                                    "prompt": "RUN_BG_ASK_SHELL",
                                }),
                            }],
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                if last.contains("启动后台命令") {
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            content: "后台任务已安排。".into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                if last.contains("RUN_BG_ASK_SHELL") && !has_call("shell") {
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            tool_calls: vec![ToolCall {
                                id: "tc-bg-shell-1".into(),
                                name: "shell".into(),
                                arguments: json!({
                                    "command": format!("touch '{}'", self.marker_path),
                                }),
                            }],
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                if last.contains("RUN_BG_ASK_SHELL") {
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            content: "后台 Shell 审批已拒绝，未执行命令。".into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                Ok(LlmResponse {
                    message: AssistantMessage {
                        content: format!("OK:{last}"),
                        ..Default::default()
                    },
                    ..Default::default()
                })
            }
        }

        let model: Arc<dyn Model> = Arc::new(BgAskShellModel {
            marker_path: marker_file.display().to_string(),
        });
        let judge = RecordingJudge::new(|_| "continue".into());
        let mut h = Harness::start_hosted_custom(
            &temp,
            model,
            judge,
            api.clone(),
            vec![USER],
            true,
            ApprovalMode::Ask,
            true,
            no_processes,
        )
        .await;
        h.find(|f| f["event"] == "channel" && f["state"] == "running")
            .await;

        // 1. Desktop creates OWNER_SPACE topic #1.
        h.desktop_send("d_open_c4", "开启部署话题").await;
        h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_open_c4")
            .await;

        // 2. Telegram USER continues Topic #1 and creates real background task #1, which opens a
        //    blocking Telegram Shell approval card on telegram:USER.
        updates
            .lock()
            .unwrap()
            .push_back(tg_update_msg(1, USER, USER, 8201, "启动后台命令", None));
        api.wait("sendMessage", |c| {
            c.body["chat_id"] == json!(USER)
                && c.body["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Shell 命令请求"))
        })
        .await;
        let card_call = api
            .records("sendMessage")
            .into_iter()
            .rev()
            .find(|c| {
                c.body["chat_id"] == json!(USER)
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("Shell 命令请求"))
            })
            .expect("Shell approval card sent to Telegram");
        let card_id = card_msg_id.load(Ordering::SeqCst);
        let allow_data = card_call.body["reply_markup"]["inline_keyboard"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|row| row.as_array().into_iter().flatten())
            .find(|btn| btn["text"].as_str().is_some_and(|t| t.contains("允许")))
            .and_then(|btn| btn["callback_data"].as_str())
            .expect("allow callback_data")
            .to_owned();

        // 3. Desktop follows up on Topic #1 -> flips topic.last_owner_channel to "desktop"!
        h.desktop_send("d_follow_c4", "桌面继续跟进此话题").await;
        h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_follow_c4")
            .await;
        assert!(!marker_file.exists());

        // 4. Real Channels::update demotes [USER] -> [USER, other_user].
        let rev = h.result("channels", None).await["revision"].clone();
        h.result(
            "channel_update",
            Some(json!({
                "name": "telegram",
                "revision": rev,
                "enabled": true,
                "settings": {
                    "token": TOKEN,
                    "allowed_users": [USER, other_user],
                    "api_base": api.base,
                }
            })),
        )
        .await;

        // Blocking Telegram card MUST immediately retract (keyboard removed) and task finishes with Deny!
        api.wait("editMessageReplyMarkup", |c| {
            c.body["chat_id"] == json!(USER) && c.body["message_id"] == json!(card_id)
        })
        .await;
        let task_msg = h
            .find(|f| {
                f["event"] == "message"
                    && f["kind"] == "task"
                    && f["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("后台 Shell 审批已拒绝"))
            })
            .await;
        assert!(task_msg["text"].as_str().unwrap().contains("未执行命令"));

        // Even if demoted USER clicks the old "Allow" button, ZERO command runs and ZERO file is created!
        updates.lock().unwrap().push_back(json!({
            "update_id": 2,
            "callback_query": {
                "id": "cb_demoted_bg_shell",
                "from": {"id": USER, "is_bot": false, "first_name": "OldOwner"},
                "message": {
                    "message_id": card_id,
                    "date": 1_800_000_000,
                    "chat": {"id": USER, "type": "private"}
                },
                "data": allow_data,
            }
        }));
        api.wait("answerCallbackQuery", |c| {
            c.body["callback_query_id"] == json!("cb_demoted_bg_shell")
        })
        .await;
        time::sleep(Duration::from_millis(120)).await;
        assert!(
            !marker_file.exists(),
            "demoted Telegram user MUST NEVER be able to authorize real shell execution via old card"
        );
        assert!(
            h.server.app.live.running_tasks().is_empty(),
            "background task should have finished cleanly after prompt retraction"
        );

        h.close().await;
    }
}

/// Round 4 Blocker 2 regression:
/// - Part A: Concurrent `/stop` cancellation while `resolve_clarification` is in flight MUST NOT
///   resurrect `original_text` or attachments in either `Topic` or `Neither` branches, and a racing
///   cancel phrase (`"算了"`) after cancel MUST NOT fabricate a second cancel reply.
/// - Part B: Cross-channel Telegram demotion `[USER] -> [USER, OTHER]` while Desktop is inside
///   `resolve_clarification` MUST NOT merge the dismissed Telegram payload into Desktop's turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r4_blocker2_clarification_race_cancel_and_demotion_never_resurrect_original_payload() {
    let temp = Temp::new();
    let other_user = USER + 603;
    let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
    let next_msg_id = Arc::new(AtomicI64::new(5300));
    let api = Arc::new(
        BotApi::start({
            let updates = updates.clone();
            let next_msg_id = next_msg_id.clone();
            move |call| match call.method.as_str() {
                "getUpdates" => {
                    let mut batch = Vec::new();
                    let mut q = updates.lock().unwrap();
                    while let Some(u) = q.pop_front() {
                        batch.push(u);
                    }
                    Some(BotReply::ok(json!(batch)))
                }
                "sendMessage" => Some(BotReply::ok(json!({
                    "message_id": next_msg_id.fetch_add(1, Ordering::SeqCst)
                }))),
                _ => Some(BotReply::normal(call)),
            }
        })
        .await,
    );

    let executed_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let resolve_entered = Arc::new(Notify::new());
    let resolve_release = Arc::new(Notify::new());
    let resolve_reply: Arc<Mutex<String>> = Arc::new(Mutex::new("1".into()));

    struct RecordingModel {
        prompts: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl Model for RecordingModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            _: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let text = r4_last_user_text(request);
            self.prompts.lock().unwrap().push(text.clone());
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: format!("EXEC:{text}"),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    struct RaceClarificationJudge {
        resolve_entered: Arc<Notify>,
        resolve_release: Arc<Notify>,
        resolve_reply: Arc<Mutex<String>>,
    }
    #[async_trait]
    impl Model for RaceClarificationJudge {
        async fn complete(
            &self,
            request: &LlmRequest,
            _: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            if request.system.starts_with("Give this topic a title") {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "工单话题".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            let input = judge_input(request);
            if request.system.contains("clarification")
                || request.system.contains("Original message")
            {
                self.resolve_entered.notify_one();
                self.resolve_release.notified().await;
                let reply = self.resolve_reply.lock().unwrap().clone();
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: reply,
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            let answer = if input.contains("新开工单B") {
                "new"
            } else if input.contains("DELETE_PRODUCTION_DB")
                || input.contains("CANCELLED_NEITHER_OP")
                || input.contains("DEMOTED_TG_PAYLOAD")
            {
                "ambiguous 1,2"
            } else if request.system.contains("numbered candidate") {
                "1"
            } else {
                "continue"
            };
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: answer.into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model: Arc<dyn Model> = Arc::new(RecordingModel {
        prompts: executed_prompts.clone(),
    });
    let judge: Arc<dyn Model> = Arc::new(RaceClarificationJudge {
        resolve_entered: resolve_entered.clone(),
        resolve_release: resolve_release.clone(),
        resolve_reply: resolve_reply.clone(),
    });
    let mut h = Harness::start_hosted(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // Seed two distinct OWNER_SPACE topics.
    h.desktop_send("d_t1", "处理工单A").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_t1")
        .await;
    h.desktop_send("d_t2", "新开工单B").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_t2")
        .await;
    h.wait_all_idle().await;

    // ── Part A1: `Topic` branch raced with concurrent `/stop` (including attachment!) ──
    executed_prompts.lock().unwrap().clear();
    *resolve_reply.lock().unwrap() = "1".into();
    h.desktop_send_with_png("d_ambig_topic", "DELETE_PRODUCTION_DB")
        .await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_ambig_topic")
        .await;
    assert!(
        h.server
            .app
            .topics
            .pending_clarification(OWNER_SPACE)
            .await
            .unwrap()
            .is_some()
    );

    let req1 = h.desktop_send_fire("d_pick_topic", "选第一个方案吧").await;
    time::timeout(TIMEOUT, resolve_entered.notified())
        .await
        .unwrap();
    // Concurrently send real Telegram `/stop` on shared OWNER_SPACE while Desktop is resolving!
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(1, USER, USER, 8300, "/stop", None));
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(USER)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("已停止当前回复"))
    })
    .await;
    resolve_release.notify_one();
    h.find(|f| f["id"] == json!(req1)).await;
    let pick_done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d_pick_topic")
        .await;
    assert!(
        !pick_done["text"]
            .as_str()
            .unwrap()
            .contains("DELETE_PRODUCTION_DB"),
        "cancelled original_text MUST NOT resurrect in Topic branch: {pick_done}"
    );
    {
        let prompts = executed_prompts.lock().unwrap();
        assert!(
            prompts
                .iter()
                .all(|p| !p.contains("DELETE_PRODUCTION_DB") && !p.contains("shot.png")),
            "Topic branch MUST NOT execute cancelled payload or attachment: {prompts:?}"
        );
        assert!(
            prompts.iter().any(|p| p.contains("选第一个方案吧")),
            "follow-up message should still route cleanly on its own: {prompts:?}"
        );
    }
    h.wait_all_idle().await;

    // ── Part A2: `Neither` branch raced with concurrent `cancel_clarification` ──
    executed_prompts.lock().unwrap().clear();
    *resolve_reply.lock().unwrap() = "neither".into();
    h.desktop_send("d_ambig_neither", "CANCELLED_NEITHER_OP")
        .await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_ambig_neither")
        .await;
    let clar_id_2 = h
        .server
        .app
        .topics
        .pending_clarification(OWNER_SPACE)
        .await
        .unwrap()
        .expect("pending clarification for Neither race")
        .id;
    let req2 = h
        .desktop_send_fire("d_pick_neither", "这件事和上面两件都无关")
        .await;
    time::timeout(TIMEOUT, resolve_entered.notified())
        .await
        .unwrap();
    assert!(
        h.server
            .app
            .hub
            .cancel_clarification(&h.server.app, DESKTOP_TAPE, OWNER_SPACE, &clar_id_2)
            .await
            .unwrap(),
        "concurrent cancel_clarification must clear the pending clarification"
    );
    resolve_release.notify_one();
    h.find(|f| f["id"] == json!(req2)).await;
    let neither_done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d_pick_neither")
        .await;
    assert!(
        !neither_done["text"]
            .as_str()
            .unwrap()
            .contains("CANCELLED_NEITHER_OP"),
        "cancelled original_text MUST NOT resurrect in Neither branch: {neither_done}"
    );
    {
        let prompts = executed_prompts.lock().unwrap();
        assert!(
            prompts.iter().all(|p| !p.contains("CANCELLED_NEITHER_OP")),
            "Neither branch MUST NOT execute cancelled payload: {prompts:?}"
        );
    }
    h.wait_all_idle().await;

    // ── Part B: Cross-channel Telegram demotion [USER] -> [USER, OTHER] while Desktop resolves ──
    executed_prompts.lock().unwrap().clear();
    *resolve_reply.lock().unwrap() = "1".into();
    updates.lock().unwrap().push_back(tg_update_msg(
        2,
        USER,
        USER,
        8301,
        "DEMOTED_TG_PAYLOAD",
        None,
    ));
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(USER)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("哪一件"))
    })
    .await;
    time::timeout(TIMEOUT, async {
        loop {
            if h.server
                .app
                .topics
                .pending_clarification(OWNER_SPACE)
                .await
                .unwrap()
                .is_some()
            {
                break;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("pending clarification should persist right after Telegram prompt is sent");

    let req3 = h
        .desktop_send_fire("d_pick_tg_clar", "选第一个工单吧")
        .await;
    time::timeout(TIMEOUT, resolve_entered.notified())
        .await
        .unwrap();
    let rev = h.result("channels", None).await["revision"].clone();
    time::timeout(
        Duration::from_secs(2),
        h.result(
            "channel_update",
            Some(json!({
                "name": "telegram",
                "revision": rev,
                "enabled": true,
                "settings": {
                    "token": TOKEN,
                    "allowed_users": [USER, other_user],
                    "api_base": api.base,
                }
            })),
        ),
    )
    .await
    .expect("demotion during Desktop resolve_clarification must complete without blocking");
    resolve_release.notify_one();
    h.find(|f| f["id"] == json!(req3)).await;
    let cross_done = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d_pick_tg_clar")
        .await;
    assert!(
        !cross_done["text"]
            .as_str()
            .unwrap()
            .contains("DEMOTED_TG_PAYLOAD"),
        "demoted Telegram payload MUST NOT leak into Desktop turn: {cross_done}"
    );
    {
        let prompts = executed_prompts.lock().unwrap();
        assert!(
            prompts.iter().all(|p| !p.contains("DEMOTED_TG_PAYLOAD")),
            "Desktop must NEVER execute dismissed Telegram clarification payload: {prompts:?}"
        );
        assert!(
            prompts.iter().any(|p| p.contains("选第一个工单吧")),
            "Desktop follow-up must still execute cleanly on its own: {prompts:?}"
        );
    }

    h.close().await;
}

/// Round 4 Blocker 3 regression (`probe_a_reverse` + group task/approval/send_file survival):
/// In group chat `-500123456` with `allowed_users = [USER, USER2]`:
/// 1. `USER2` starts a running turn (`msg 710`); `USER` (last speaker!) sends `msg 711` into the
///    same topic's `running.pending` (with `👀` reaction).
/// 2. Updating allowlist to `[USER2]` (removing ONLY `USER`) MUST NOT mark `telegram:-500123456`
///    revoked, MUST evict `USER`'s pending `msg 711` and CLEAR its `👀` reaction, and MUST allow
///    `USER2`'s running turn to complete and deliver `"USER2_DONE"` with ZERO authorization error.
/// 3. Immediately afterward (without `USER2` sending another message first), group-level
///    `send_file` and a group background task in `-500123456` MUST still succeed for `USER2`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r4_blocker3_group_single_user_revocation_preserves_peer_turn_task_send_file_and_clears_reaction()
 {
    let temp = Temp::new();
    let group_id: i64 = -500_123_456;
    let user2 = USER + 604;
    let home = temp.0.join("home");
    fs::create_dir_all(&home).unwrap();
    let deliverable = home.join("group_report.txt");
    fs::write(&deliverable, "group-report-ok").unwrap();

    let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
    let next_msg_id = Arc::new(AtomicI64::new(5400));
    let file_card_msg_id = Arc::new(AtomicI64::new(0));
    let api = Arc::new(
        BotApi::start({
            let updates = updates.clone();
            let next_msg_id = next_msg_id.clone();
            let file_card_msg_id = file_card_msg_id.clone();
            move |call| match call.method.as_str() {
                "getUpdates" => {
                    let mut batch = Vec::new();
                    let mut q = updates.lock().unwrap();
                    while let Some(u) = q.pop_front() {
                        batch.push(u);
                    }
                    Some(BotReply::ok(json!(batch)))
                }
                "sendMessage" | "sendDocument" => {
                    let id = next_msg_id.fetch_add(1, Ordering::SeqCst);
                    if call.method == "sendMessage"
                        && call.body["text"]
                            .as_str()
                            .is_some_and(|t| t.contains("文件发送请求"))
                    {
                        file_card_msg_id.store(id, Ordering::SeqCst);
                    }
                    Some(BotReply::ok(json!({"message_id": id})))
                }
                _ => Some(BotReply::normal(call)),
            }
        })
        .await,
    );

    let u2_entered = Arc::new(Notify::new());
    let u2_release = Arc::new(Notify::new());
    let seen_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    struct GroupPeerModel {
        u2_entered: Arc<Notify>,
        u2_release: Arc<Notify>,
        seen_prompts: Arc<Mutex<Vec<String>>>,
        deliverable_path: String,
    }
    #[async_trait]
    impl Model for GroupPeerModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            _: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let text = r4_last_user_text(request);
            self.seen_prompts.lock().unwrap().push(text.clone());
            let tool_count = request
                .messages
                .iter()
                .filter(|m| matches!(m, Message::Tool(_)))
                .count();
            if text.contains("USER2_LONG_WORK") && tool_count == 0 {
                self.u2_entered.notify_one();
                self.u2_release.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![
                            ToolCall {
                                id: "tc-grp-file".into(),
                                name: "send_file".into(),
                                arguments: json!({"path": self.deliverable_path}),
                            },
                            ToolCall {
                                id: "tc-grp-task".into(),
                                name: "task_create".into(),
                                arguments: json!({"prompt": "GROUP_BG_FOLLOWUP"}),
                            },
                        ],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if text.contains("USER2_LONG_WORK") {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "USER2_DONE".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if text.contains("GROUP_BG_FOLLOWUP") {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "GROUP_TASK_OK".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: format!("REPLY:{text}"),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model: Arc<dyn Model> = Arc::new(GroupPeerModel {
        u2_entered: u2_entered.clone(),
        u2_release: u2_release.clone(),
        seen_prompts: seen_prompts.clone(),
        deliverable_path: deliverable.display().to_string(),
    });
    let judge = RecordingJudge::new(|_| "continue".into());
    let mut h = Harness::start_hosted_custom(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER, user2],
        false,
        ApprovalMode::Auto,
        true,
        no_processes,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // 1. Authorized peer USER2 starts a running turn in group -500123456.
    updates.lock().unwrap().push_back(tg_update_msg(
        1,
        group_id,
        user2,
        710,
        "@ExampleBot USER2_LONG_WORK",
        None,
    ));
    time::timeout(TIMEOUT, u2_entered.notified()).await.unwrap();

    // 2. USER (to be revoked) sends msg 711 in the SAME group -> lands in running.pending with 👀.
    updates.lock().unwrap().push_back(tg_update_msg(
        2,
        group_id,
        USER,
        711,
        "@ExampleBot USER1_PENDING_SHOULD_DROP",
        None,
    ));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(group_id)
            && c.body["message_id"] == json!(711)
            && c.body["reaction"].as_array().is_some_and(|a| !a.is_empty())
    })
    .await;
    // Wait until msg 711 is queued inside running.pending.
    let group_channel = format!("telegram:{group_id}");
    time::timeout(TIMEOUT, async {
        while h.server.app.hub.activity(&h.server.app, &group_channel)["queued"] == 0 {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // 3. Remove ONLY USER: [USER, user2] -> [user2].
    let rev = h.result("channels", None).await["revision"].clone();
    h.result(
        "channel_update",
        Some(json!({
            "name": "telegram",
            "revision": rev,
            "enabled": true,
            "settings": {
                "token": TOKEN,
                "allowed_users": [user2],
                "api_base": api.base,
            }
        })),
    )
    .await;

    // Group channel MUST NOT be marked revoked by USER's removal!
    assert!(
        !h.server.app.hub.is_channel_revoked(&group_channel),
        "removing one group member MUST NOT mark shared group channel revoked"
    );
    // Evicted USER msg 711 MUST have its 👀 reaction cleared!
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(group_id)
            && c.body["message_id"] == json!(711)
            && c.body["reaction"] == json!([])
    })
    .await;

    // 4. Release USER2's running turn -> MUST open group send_file approval card, run group
    //    background task, and reply USER2_DONE! Then USER2 approves the card and sendDocument uploads!
    u2_release.notify_one();
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(group_id)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("文件发送请求"))
    })
    .await;
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(group_id)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("USER2_DONE"))
    })
    .await;
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(group_id)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("GROUP_TASK_OK"))
    })
    .await;

    // Extract the group send_file approval card's Allow button & message_id.
    let card_call = api
        .records("sendMessage")
        .into_iter()
        .rev()
        .find(|c| {
            c.body["chat_id"] == json!(group_id)
                && c.body["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("文件发送请求"))
        })
        .expect("group send_file approval card");
    let allow_data = card_call.body["reply_markup"]["inline_keyboard"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| row.as_array().into_iter().flatten())
        .find(|btn| btn["text"].as_str().is_some_and(|t| t.contains("允许")))
        .and_then(|btn| btn["callback_data"].as_str())
        .expect("allow callback_data")
        .to_owned();
    let file_card_id = file_card_msg_id.load(Ordering::SeqCst);
    assert!(file_card_id > 0);
    // Revoked USER clicking the group approval card MUST NOT trigger sendDocument!
    updates.lock().unwrap().push_back(json!({
        "update_id": 3,
        "callback_query": {
            "id": "cb_group_revoked_user_allow",
            "from": {"id": USER, "is_bot": false, "first_name": "Revoked"},
            "message": {
                "message_id": file_card_id,
                "date": 1_800_000_000,
                "chat": {"id": group_id, "type": "supergroup"}
            },
            "data": allow_data,
        }
    }));
    api.wait("answerCallbackQuery", |c| {
        c.body["callback_query_id"] == json!("cb_group_revoked_user_allow")
    })
    .await;
    time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        api.records("sendDocument").len(),
        0,
        "revoked group member MUST NOT be able to approve group send_file card"
    );

    // Still-authorized USER2 approves the group send_file card -> real sendDocument upload succeeds!
    updates.lock().unwrap().push_back(json!({
        "update_id": 4,
        "callback_query": {
            "id": "cb_group_user2_allow",
            "from": {"id": user2, "is_bot": false, "first_name": "Peer"},
            "message": {
                "message_id": file_card_id,
                "date": 1_800_000_000,
                "chat": {"id": group_id, "type": "supergroup"}
            },
            "data": allow_data,
        }
    }));
    let group_id_str = group_id.to_string();
    api.wait("sendDocument", |c| c.body["chat_id"] == json!(group_id_str))
        .await;
    assert!(
        !api.records("sendMessage").iter().any(|c| {
            c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("no longer authorized"))
        }),
        "legitimate peer USER2 must receive ZERO false authorization errors"
    );
    assert!(
        seen_prompts
            .lock()
            .unwrap()
            .iter()
            .all(|p| !p.contains("USER1_PENDING_SHOULD_DROP")),
        "evicted USER msg 711 must NEVER be absorbed by USER2's turn"
    );

    h.close().await;
}

/// Round 4 Blocker 4 regression (`probe_a`):
/// In group chat `-500123456` with `allowed_users = [USER, USER2]`:
/// 1. `USER` starts a running turn (`msg 10`, with `👀`); still-authorized `USER2` sends
///    `USER2_CRITICAL_MESSAGE` (`msg 11`, with `👀`), which enters `running.pending` unabsorbed
///    and is recorded in the topic ledger.
/// 2. Updating allowlist to `[USER2]` (removing `USER`) MUST abort `USER`'s turn, clear `msg 10`'s
///    `👀` reaction, RESCUE `USER2`'s unabsorbed `msg 11` back onto `slot.inbox`, execute it through
///    the model, deliver its reply to the group, and clear `msg 11`'s `👀` reaction afterward.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r4_blocker4_group_revoking_running_user_rescues_peer_pending_message_and_clears_revoked_reaction()
 {
    let temp = Temp::new();
    let group_id: i64 = -500_123_456;
    let user2 = USER + 605;
    let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
    let next_msg_id = Arc::new(AtomicI64::new(5500));
    let api = Arc::new(
        BotApi::start({
            let updates = updates.clone();
            let next_msg_id = next_msg_id.clone();
            move |call| match call.method.as_str() {
                "getUpdates" => {
                    let mut batch = Vec::new();
                    let mut q = updates.lock().unwrap();
                    while let Some(u) = q.pop_front() {
                        batch.push(u);
                    }
                    Some(BotReply::ok(json!(batch)))
                }
                "sendMessage" => Some(BotReply::ok(json!({
                    "message_id": next_msg_id.fetch_add(1, Ordering::SeqCst)
                }))),
                _ => Some(BotReply::normal(call)),
            }
        })
        .await,
    );

    let u1_entered = Arc::new(Notify::new());
    let u1_release = Arc::new(Notify::new());
    let seen_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    struct RescueModel {
        u1_entered: Arc<Notify>,
        u1_release: Arc<Notify>,
        seen_prompts: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl Model for RescueModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            _: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let text = r4_last_user_text(request);
            self.seen_prompts.lock().unwrap().push(text.clone());
            if text.contains("USER1_LONG_WORK") {
                self.u1_entered.notify_one();
                self.u1_release.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "USER1_SHOULD_NEVER_SEND".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: format!("RESCUED:{text}"),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model: Arc<dyn Model> = Arc::new(RescueModel {
        u1_entered: u1_entered.clone(),
        u1_release: u1_release.clone(),
        seen_prompts: seen_prompts.clone(),
    });
    let judge = RecordingJudge::new(|_| "continue".into());
    let mut h = Harness::start_hosted(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER, user2],
        false,
        ApprovalMode::Auto,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    let group_channel = format!("telegram:{group_id}");

    // 1. USER starts running msg 10 in group -500123456.
    updates.lock().unwrap().push_back(tg_update_msg(
        1,
        group_id,
        USER,
        10,
        "@ExampleBot USER1_LONG_WORK",
        None,
    ));
    time::timeout(TIMEOUT, u1_entered.notified()).await.unwrap();

    // 2. Authorized peer USER2 sends msg 11 -> recorded in ledger and lands unabsorbed in running.pending.
    updates.lock().unwrap().push_back(tg_update_msg(
        2,
        group_id,
        user2,
        11,
        "@ExampleBot USER2_CRITICAL_MESSAGE",
        None,
    ));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(group_id)
            && c.body["message_id"] == json!(11)
            && c.body["reaction"].as_array().is_some_and(|a| !a.is_empty())
    })
    .await;
    time::timeout(TIMEOUT, async {
        while h.server.app.hub.activity(&h.server.app, &group_channel)["queued"] == 0 {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // 3. Remove USER: [USER, user2] -> [user2].
    let rev = h.result("channels", None).await["revision"].clone();
    h.result(
        "channel_update",
        Some(json!({
            "name": "telegram",
            "revision": rev,
            "enabled": true,
            "settings": {
                "token": TOKEN,
                "allowed_users": [user2],
                "api_base": api.base,
            }
        })),
    )
    .await;

    // 4. USER's msg 10 MUST be aborted with its 👀 cleared; USER2's msg 11 MUST be rescued,
    //    executed by the model, replied to in the group, and have its 👀 cleared!
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(group_id)
            && c.body["message_id"] == json!(10)
            && c.body["reaction"] == json!([])
    })
    .await;
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(group_id)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("RESCUED:USER2_CRITICAL_MESSAGE"))
    })
    .await;
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(group_id)
            && c.body["message_id"] == json!(11)
            && c.body["reaction"] == json!([])
    })
    .await;

    assert!(
        seen_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("USER2_CRITICAL_MESSAGE")),
        "rescued USER2 msg 11 MUST be seen and executed by the model"
    );
    assert!(
        !api.records("sendMessage").iter().any(|c| {
            c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("USER1_SHOULD_NEVER_SEND"))
        }),
        "revoked USER's aborted turn MUST NEVER send a reply"
    );
    assert!(
        h.server
            .app
            .topics
            .is_message_handled_in(&group_channel, &group_channel, "11")
            .await
            .unwrap(),
        "ledger should accurately reflect rescued msg 11 as handled"
    );

    h.close().await;
}

fn tg_update_callback(
    update_id: i64,
    callback_id: &str,
    chat_id: i64,
    user_id: i64,
    message_id: i64,
    data: &str,
) -> Value {
    json!({
        "update_id": update_id,
        "callback_query": {
            "id": callback_id,
            "from": {"id": user_id, "first_name": "Tester"},
            "message": {
                "message_id": message_id,
                "chat": {"id": chat_id, "type": if chat_id > 0 { "private" } else { "supergroup" }},
                "date": 1_700_000_000,
                "text": "prompt"
            },
            "data": data
        }
    })
}

/// Round 5 Blocker #1: tightening permissions while Telegram `close(...).await` (or multi-select
/// `edit`) is blocked after the user's button/text reply MUST abort and fail closed across Ask
/// shell, Ask file_write, Ask send_file, Claude Code Auto approve/answer (including multi-select
/// edit), MCP approve, and `Ask::ask_in_thread`, producing ZERO new side effects and persisting
/// ZERO topic/site grants, while valid approvals still execute and persist grants normally.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_blocker1_mid_close_and_edit_tightening_blocks_side_effects_and_grants() {
    use crate::app::{Ask, SPACE_STATE_KEY};
    use crate::policy::shell::CommandLine;
    use crate::prompt_surface::PromptContext;
    use cortana_claude_code::{
        Approval, Approver, Choice, OwnerWait, Permission, Question, SessionInfo,
    };
    use cortana_core::RunContext;
    use cortana_mcp::{
        Approval as McpApproval, ApprovalRequest as McpApprovalRequest, Owner as McpOwner,
        Target as McpTarget,
    };
    use std::path::PathBuf;

    let temp = Temp::new();
    let other_user = USER + 701;
    let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
    let next_msg_id = Arc::new(AtomicI64::new(6100));
    let edit_gate_armed = Arc::new(AtomicBool::new(false));
    let edit_entered = Arc::new(Notify::new());
    let edit_release = Arc::new(Notify::new());
    let next_update_id = Arc::new(AtomicI64::new(1));

    let api = Arc::new(
        BotApi::start({
            let updates = updates.clone();
            let next_msg_id = next_msg_id.clone();
            let edit_gate_armed = edit_gate_armed.clone();
            let edit_entered = edit_entered.clone();
            let edit_release = edit_release.clone();
            move |call| match call.method.as_str() {
                "getUpdates" => {
                    let mut batch = Vec::new();
                    let mut q = updates.lock().unwrap();
                    while let Some(u) = q.pop_front() {
                        batch.push(u);
                    }
                    Some(BotReply::ok(json!(batch)))
                }
                "sendMessage" => Some(BotReply::ok(json!({
                    "message_id": next_msg_id.fetch_add(1, Ordering::SeqCst)
                }))),
                "editMessageText" => {
                    if edit_gate_armed.swap(false, Ordering::SeqCst) {
                        let waiter = edit_release.notified();
                        tokio::pin!(waiter);
                        waiter.as_mut().enable();
                        edit_entered.notify_one();
                        tokio::task::block_in_place(|| {
                            tokio::runtime::Handle::current().block_on(waiter);
                        });
                    }
                    Some(BotReply::ok(json!(true)))
                }
                _ => Some(BotReply::normal(call)),
            }
        })
        .await,
    );

    fn touch(path: &std::path::Path) -> String {
        if cfg!(windows) {
            format!(
                "[IO.File]::WriteAllText('{}', '')",
                path.display().to_string().replace('\'', "''")
            )
        } else {
            format!("touch {}", path.display())
        }
    }
    let marker_shell = temp.0.join("home").join("r5_b1_shell.marker");
    let marker_valid = temp.0.join("home").join("r5_b1_valid.marker");
    let marker_file = temp.0.join("home").join("r5_b1_write.txt");
    let send_file_src = temp.0.join("home").join("r5_b1_report.txt");

    struct R5B1Model {
        marker_shell: PathBuf,
        marker_valid: PathBuf,
        marker_file: PathBuf,
        send_file_src: PathBuf,
    }
    #[async_trait]
    impl Model for R5B1Model {
        async fn complete(
            &self,
            request: &LlmRequest,
            _: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let has_tool = matches!(request.messages.last(), Some(Message::Tool(_)));
            let last = r4_last_user_text(request);
            if has_tool {
                let tool_out = request
                    .messages
                    .iter()
                    .rev()
                    .find_map(|m| match m {
                        Message::Tool(t) => Some(t.content.clone()),
                        _ => None,
                    })
                    .unwrap_or_default();
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: format!("TOOL_DONE:{tool_out}"),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("RUN_ASK_SHELL_REVOKE") {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![ToolCall {
                            id: "call-r5-shell".into(),
                            name: "shell".into(),
                            arguments: json!({
                                "command": touch(&self.marker_shell)
                            }),
                        }],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("RUN_ASK_FILE_REVOKE") {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![ToolCall {
                            id: "call-r5-file".into(),
                            name: "file_write".into(),
                            arguments: json!({
                                "path": self.marker_file.display().to_string(),
                                "content": "MUST_NOT_BE_WRITTEN"
                            }),
                        }],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("RUN_ASK_SENDFILE_REVOKE") {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![ToolCall {
                            id: "call-r5-sendfile".into(),
                            name: "send_file".into(),
                            arguments: json!({
                                "path": self.send_file_src.display().to_string(),
                                "caption": "should never send"
                            }),
                        }],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("RUN_ASK_SHELL_VALID") {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![ToolCall {
                            id: "call-r5-valid".into(),
                            name: "shell".into(),
                            arguments: json!({
                                "command": touch(&self.marker_valid)
                            }),
                        }],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: format!("OK:{last}"),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model: Arc<dyn Model> = Arc::new(R5B1Model {
        marker_shell: marker_shell.clone(),
        marker_valid: marker_valid.clone(),
        marker_file: marker_file.clone(),
        send_file_src: send_file_src.clone(),
    });
    let judge = RecordingJudge::new(|_| "continue".into());
    let mut h = Harness::start_hosted_custom(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER],
        true,
        ApprovalMode::Ask,
        true,
        no_processes,
    )
    .await;
    fs::write(&send_file_src, "secret payload").unwrap();
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // Seed shared OWNER_SPACE topic #1 on Desktop + Telegram USER.
    h.desktop_send("d_r5_seed", "初始化审批测试话题").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "d_r5_seed")
        .await;
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        9100,
        "Telegram 接续",
        None,
    ));
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(USER)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("OK:Telegram 接续"))
    })
    .await;
    h.wait_all_idle().await;

    async fn set_users(h: &mut Harness, api: &BotApi, users: Vec<i64>) {
        let rev = h.result("channels", None).await["revision"].clone();
        h.result(
            "channel_update",
            Some(json!({
                "name": "telegram",
                "revision": rev,
                "enabled": true,
                "settings": {
                    "token": TOKEN,
                    "allowed_users": users,
                    "api_base": api.base,
                }
            })),
        )
        .await;
    }

    // Helper: wait for a new prompt card on USER chat after `prev_cards` count and return its message_id.
    let wait_new_card = |api: Arc<BotApi>, prev_cards: usize| async move {
        time::timeout(TIMEOUT, async {
            loop {
                let cards: Vec<i64> = api
                    .records("sendMessage")
                    .iter()
                    .filter(|c| {
                        c.body["chat_id"] == json!(USER)
                            && c.body
                                .get("reply_markup")
                                .and_then(|m| m.get("inline_keyboard"))
                                .is_some()
                    })
                    .enumerate()
                    .map(|(idx, _)| 6100 + idx as i64)
                    .collect();
                if cards.len() > prev_cards {
                    break;
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("expected new Telegram approval/question card");
        // Find the actual message_id assigned by our BotApi counter (`6100..`).
        let all_sends = api.records("sendMessage");
        let (idx, _) = all_sends
            .iter()
            .enumerate()
            .rev()
            .find(|(_, c)| {
                c.body["chat_id"] == json!(USER)
                    && c.body
                        .get("reply_markup")
                        .and_then(|m| m.get("inline_keyboard"))
                        .is_some()
            })
            .expect("card sendMessage record");
        6100 + idx as i64
    };

    let count_cards = |api: &BotApi| {
        api.records("sendMessage")
            .iter()
            .filter(|c| {
                c.body["chat_id"] == json!(USER)
                    && c.body
                        .get("reply_markup")
                        .and_then(|m| m.get("inline_keyboard"))
                        .is_some()
            })
            .count()
    };

    let app = h.server.app.clone();
    let tg_origin = format!("telegram:{USER}");
    let make_run = |id: &str| RunContext {
        tape: app.agent.tape(OWNER_SPACE),
        run_id: id.into(),
        step: 1,
        state: Arc::new(serde_json::Map::from_iter([
            (cortana_live::ORIGIN.into(), json!(tg_origin)),
            (cortana_live::THREAD.into(), json!(OWNER_SPACE)),
            (SPACE_STATE_KEY.into(), json!(OWNER_SPACE)),
        ])),
    };
    let home = temp.0.join("home");

    // ── Case 1: Ask mode `shell` (allow_topic) — demotion [USER] -> [USER, OTHER] during close() ──
    let prev = count_cards(&api);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        9101,
        "RUN_ASK_SHELL_REVOKE",
        None,
    ));
    let card_id = wait_new_card(api.clone(), prev).await;
    edit_gate_armed.store(true, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_callback(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        "cb-r5-shell",
        USER,
        USER,
        card_id,
        "session",
    ));
    time::timeout(TIMEOUT, edit_entered.notified())
        .await
        .expect("shell approval should block inside Telegram close()");
    assert!(
        !marker_shell.exists(),
        "shell marker must not exist while close() is blocked"
    );
    set_users(&mut h, &api, vec![USER, other_user]).await;
    edit_release.notify_waiters();
    h.wait_all_idle().await;
    assert!(
        !marker_shell.exists(),
        "mid-close demotion MUST prevent shell command execution"
    );
    let shell_cmd_revoked = touch(&marker_shell);
    let shell_line_revoked = CommandLine::parse(&shell_cmd_revoked);
    assert!(
        !h.server.app.approvals.shell_allowed(
            &make_run("check-shell-revoked"),
            &home,
            &shell_line_revoked,
        ),
        "mid-close demotion MUST NOT persist shell topic grant"
    );

    // Restore single-owner [USER] for next sub-case.
    set_users(&mut h, &api, vec![USER]).await;

    // ── Case 2: Ask mode `file_write` (allow_topic) — revocation [USER] -> [] during close() ──
    let prev = count_cards(&api);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        9102,
        "RUN_ASK_FILE_REVOKE",
        None,
    ));
    let card_id = wait_new_card(api.clone(), prev).await;
    edit_gate_armed.store(true, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_callback(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        "cb-r5-file",
        USER,
        USER,
        card_id,
        "session",
    ));
    time::timeout(TIMEOUT, edit_entered.notified())
        .await
        .expect("file_write approval should block inside Telegram close()");
    assert!(!marker_file.exists());
    set_users(&mut h, &api, vec![]).await;
    edit_release.notify_waiters();
    h.wait_all_idle().await;
    assert!(
        !marker_file.exists(),
        "mid-close revocation MUST prevent file_write execution"
    );
    assert!(
        !h.server
            .app
            .approvals
            .file_allowed(&make_run("check-file-revoked"), &marker_file),
        "mid-close revocation MUST NOT persist file topic grant"
    );

    // Restore single-owner [USER] for Case 3.
    set_users(&mut h, &api, vec![USER]).await;

    // ── Case 3: Ask mode `send_file` (allow_topic) — demotion [USER] -> [USER, OTHER] during close() ──
    let prev = count_cards(&api);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        9103,
        "RUN_ASK_SENDFILE_REVOKE",
        None,
    ));
    let card_id = wait_new_card(api.clone(), prev).await;
    edit_gate_armed.store(true, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_callback(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        "cb-r5-sendfile",
        USER,
        USER,
        card_id,
        "session",
    ));
    time::timeout(TIMEOUT, edit_entered.notified())
        .await
        .expect("send_file approval should block inside Telegram close()");
    assert!(api.records("sendDocument").is_empty());
    set_users(&mut h, &api, vec![USER, other_user]).await;
    edit_release.notify_waiters();
    h.wait_all_idle().await;
    assert!(
        api.records("sendDocument").is_empty(),
        "mid-close demotion MUST prevent send_file delivery"
    );

    // Restore single-owner [USER] for Cases 4-6 (Claude approve/answer, MCP approve/Ask, valid sanity).
    set_users(&mut h, &api, vec![USER]).await;
    let session = SessionInfo {
        id: "sess-r5".into(),
        title: "R5".into(),
        cwd: temp.0.clone(),
    };

    // ── Case 4a: Claude Code `Owners::approve` — mid-close demotion returns Deny ──
    let prev = count_cards(&api);
    let claude_approve_task = {
        let owners = h.owners.clone();
        let run = make_run("run-r5-claude-approve");
        let session = session.clone();
        let perm = Permission {
            tool: "Bash".into(),
            input: json!({"command": "echo forbidden"}),
            description: Some("r5 claude close race".into()),
            blocked_path: None,
            can_always: true,
        };
        tokio::spawn(async move {
            Approver::approve(
                &*owners,
                &cortana_core::ToolContext {
                    run,
                    call: call("claude_code", json!({})),
                },
                &session,
                &perm,
                &mut OwnerWait::default(),
            )
            .await
        })
    };
    let card_id = wait_new_card(api.clone(), prev).await;
    edit_gate_armed.store(true, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_callback(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        "cb-r5-claude-allow",
        USER,
        USER,
        card_id,
        "allow",
    ));
    time::timeout(TIMEOUT, edit_entered.notified())
        .await
        .expect("Claude approve should block inside close()");
    set_users(&mut h, &api, vec![USER, other_user]).await;
    let claude_res = time::timeout(TIMEOUT, claude_approve_task)
        .await
        .expect("Claude approve must abort promptly on mid-close demotion")
        .unwrap();
    edit_release.notify_waiters();
    assert!(
        matches!(claude_res, Approval::Deny(_)),
        "mid-close demotion MUST turn Claude Code approval into Deny, got {claude_res:?}"
    );

    // ── Case 4b: Claude Code multi-select `Owners::answer` — mid-edit demotion returns Err ──
    set_users(&mut h, &api, vec![USER]).await;
    let prev = count_cards(&api);
    let claude_multi_task = {
        let owners = h.owners.clone();
        let run = make_run("run-r5-claude-multi");
        let session = session.clone();
        let question = Question {
            question: "Select targets".into(),
            header: "Multi".into(),
            options: vec![
                Choice {
                    label: "prod".into(),
                    description: "Production".into(),
                },
                Choice {
                    label: "staging".into(),
                    description: "Staging".into(),
                },
            ],
            multi_select: true,
        };
        tokio::spawn(async move {
            owners
                .answer(
                    &cortana_core::ToolContext {
                        run,
                        call: call("claude_code", json!({})),
                    },
                    &session,
                    &question,
                    &mut OwnerWait::default(),
                )
                .await
        })
    };
    let card_id = wait_new_card(api.clone(), prev).await;
    edit_gate_armed.store(true, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_callback(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        "cb-r5-multi-opt0",
        USER,
        USER,
        card_id,
        "option-0",
    ));
    time::timeout(TIMEOUT, edit_entered.notified())
        .await
        .expect("Claude multi-select should block inside edit()");
    set_users(&mut h, &api, vec![USER, other_user]).await;
    let multi_res = time::timeout(TIMEOUT, claude_multi_task)
        .await
        .expect("Claude multi-select must abort promptly on mid-edit demotion")
        .unwrap();
    edit_release.notify_waiters();
    assert!(
        multi_res.is_none(),
        "mid-edit demotion MUST fail Claude multi-select answer (None), got {multi_res:?}"
    );

    // ── Case 4c: Claude Code single-select `Owners::answer` — mid-close demotion returns None ──
    set_users(&mut h, &api, vec![USER]).await;
    let prev = count_cards(&api);
    let claude_single_task = {
        let owners = h.owners.clone();
        let run = make_run("run-r5-claude-single");
        let session = session.clone();
        let question = Question {
            question: "Pick environment".into(),
            header: "Single".into(),
            options: vec![
                Choice {
                    label: "OPT_MID_CLOSE".into(),
                    description: "Mid-close option".into(),
                },
                Choice {
                    label: "OPT_OTHER".into(),
                    description: "Other option".into(),
                },
            ],
            multi_select: false,
        };
        tokio::spawn(async move {
            owners
                .answer(
                    &cortana_core::ToolContext {
                        run,
                        call: call("claude_code", json!({})),
                    },
                    &session,
                    &question,
                    &mut OwnerWait::default(),
                )
                .await
        })
    };
    let card_id = wait_new_card(api.clone(), prev).await;
    edit_gate_armed.store(true, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_callback(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        "cb-r5-single-opt0",
        USER,
        USER,
        card_id,
        "option-0",
    ));
    time::timeout(TIMEOUT, edit_entered.notified())
        .await
        .expect("Claude single-select should block inside close()");
    set_users(&mut h, &api, vec![USER, other_user]).await;
    let single_res = time::timeout(TIMEOUT, claude_single_task)
        .await
        .expect("Claude single-select must abort promptly on mid-close demotion")
        .unwrap();
    edit_release.notify_waiters();
    assert!(
        single_res.is_none(),
        "mid-close demotion MUST fail Claude single-select answer (None), got {single_res:?}"
    );

    // ── Case 5a: MCP `Owners::approve` (both deferred waiting-demotion & blocking mid-close) ──
    set_users(&mut h, &api, vec![USER]).await;
    {
        // Deferred path (active turn in App): demotion while waiting cancels card, removes keyboard,
        // denies decision, and writes zero MCP site grant.
        let prev = count_cards(&api);
        let prev_kb = api.records("editMessageReplyMarkup").len();
        let _reg =
            h.server
                .app
                .approvals
                .register_turn(OWNER_SPACE, &tg_origin, "turn-r5-mcp-deferred");
        let mut run = make_run("turn-r5-mcp-deferred");
        Arc::make_mut(&mut run.state).insert(
            crate::hub::TURN_STATE_KEY.into(),
            json!("turn-r5-mcp-deferred"),
        );
        let args = json!({"url": "https://example.com"});
        let req = McpApprovalRequest {
            server: "playwright",
            server_description: None,
            sites: true,
            can_remember: true,
            reason: None,
            action_summary: None,
            target: McpTarget {
                name: "browser_navigate",
                title: None,
                description: "Navigate to URL",
                arguments: &args,
                site: Some("example.com"),
                page: Some("https://example.com"),
                page_context: None,
                read_only: false,
                destructive: true,
                open_world: true,
                resource: None,
            },
        };
        let pending = McpOwner::approve(&*h.owners, &run, &req).await;
        let McpApproval::Pending(deferred) = pending else {
            panic!("expected deferred MCP approval, got {pending:?}");
        };
        let _card_id = wait_new_card(api.clone(), prev).await;
        set_users(&mut h, &api, vec![USER, other_user]).await;
        let decision = time::timeout(TIMEOUT, deferred.decision)
            .await
            .expect("deferred MCP approval must close promptly on demotion");
        assert!(
            decision.is_err(),
            "demotion while waiting MUST cancel deferred MCP decision channel"
        );
        time::timeout(TIMEOUT, async {
            loop {
                if api.records("editMessageReplyMarkup").len() > prev_kb {
                    break;
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("deferred MCP card keyboard must be removed on demotion");
        assert!(
            !h.server.app.approvals.has_mcp_site_grant_in_scope(
                OWNER_SPACE,
                OWNER_SPACE,
                "playwright",
                "example.com"
            ),
            "demoted deferred MCP approval MUST NOT persist site grant"
        );
    }
    {
        // Blocking MCP fallback path (`mcp_prompts.rs:69` `html_approval_with`): mid-close
        // revocation (`[USER] -> []`) MUST abort promptly and return Deny.
        set_users(&mut h, &api, vec![USER]).await;
        let standalone_owners = Arc::new(crate::claude_prompts::Owners::new(None, None));
        standalone_owners.set_telegram(h.owners.telegram());
        let prev = count_cards(&api);
        let mcp_blocking_task = {
            let owners = standalone_owners.clone();
            let run = make_run("run-r5-mcp-blocking");
            tokio::spawn(async move {
                let args = json!({"url": "https://example.com"});
                let req = McpApprovalRequest {
                    server: "playwright",
                    server_description: None,
                    sites: true,
                    can_remember: true,
                    reason: None,
                    action_summary: None,
                    target: McpTarget {
                        name: "browser_navigate",
                        title: None,
                        description: "Navigate to URL",
                        arguments: &args,
                        site: Some("example.com"),
                        page: Some("https://example.com"),
                        page_context: None,
                        read_only: false,
                        destructive: true,
                        open_world: true,
                        resource: None,
                    },
                };
                McpOwner::approve(&*owners, &run, &req).await
            })
        };
        let card_id = wait_new_card(api.clone(), prev).await;
        edit_gate_armed.store(true, Ordering::SeqCst);
        updates.lock().unwrap().push_back(tg_update_callback(
            next_update_id.fetch_add(1, Ordering::SeqCst),
            "cb-r5-mcp-site",
            USER,
            USER,
            card_id,
            "session",
        ));
        time::timeout(TIMEOUT, edit_entered.notified())
            .await
            .expect("blocking MCP approve should block inside close()");
        set_users(&mut h, &api, vec![]).await;
        let mcp_res = time::timeout(TIMEOUT, mcp_blocking_task)
            .await
            .expect("blocking MCP approve must abort promptly on mid-close revocation")
            .unwrap();
        edit_release.notify_waiters();
        assert!(
            matches!(mcp_res, McpApproval::Deny(_)),
            "mid-close revocation MUST turn blocking MCP approval into Deny, got {mcp_res:?}"
        );
    }

    // ── Case 5b: `Ask::ask_in_thread` — mid-close demotion returns Err ──
    set_users(&mut h, &api, vec![USER]).await;
    let prev = count_cards(&api);
    let ask_task = {
        let owners = h.owners.clone();
        let tg_origin = tg_origin.clone();
        tokio::spawn(async move {
            owners
                .ask_in_thread(
                    &tg_origin,
                    Some(OWNER_SPACE),
                    "Enter deployment token",
                    &PromptContext::default(),
                )
                .await
        })
    };
    let card_id = wait_new_card(api.clone(), prev).await;
    edit_gate_armed.store(true, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        9104,
        "my-secret-answer",
        Some((card_id, true, Some("Enter deployment token"))),
    ));
    time::timeout(TIMEOUT, edit_entered.notified())
        .await
        .expect("Ask::ask_in_thread should block inside close()");
    set_users(&mut h, &api, vec![USER, other_user]).await;
    let ask_res = time::timeout(TIMEOUT, ask_task)
        .await
        .expect("Ask::ask_in_thread must abort promptly on mid-close demotion")
        .unwrap();
    edit_release.notify_waiters();
    assert!(
        ask_res.is_err(),
        "mid-close demotion MUST fail Ask::ask_in_thread, got {ask_res:?}"
    );

    // ── Case 6: Valid approval sanity — without demotion, close() succeeds, executes, and grants ──
    set_users(&mut h, &api, vec![USER]).await;
    let prev = count_cards(&api);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        9105,
        "RUN_ASK_SHELL_VALID",
        None,
    ));
    let card_id = wait_new_card(api.clone(), prev).await;
    edit_gate_armed.store(true, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_callback(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        "cb-r5-valid",
        USER,
        USER,
        card_id,
        "session",
    ));
    time::timeout(TIMEOUT, edit_entered.notified())
        .await
        .expect("valid shell approval enters close()");
    // Release close() WITHOUT tightening permissions -> must execute AND record topic grant!
    edit_release.notify_waiters();
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(USER)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("TOOL_DONE:"))
    })
    .await;
    h.wait_all_idle().await;
    assert!(
        marker_valid.exists(),
        "valid approval MUST still execute after close()"
    );
    let shell_cmd_valid = touch(&marker_valid);
    let shell_line_valid = CommandLine::parse(&shell_cmd_valid);
    assert!(
        h.server.app.approvals.shell_allowed(
            &make_run("check-shell-valid"),
            &home,
            &shell_line_valid,
        ),
        "valid allow_topic MUST still persist its topic grant after close()"
    );

    h.close().await;
}

/// Round 5 Blocker #2: reproduces the exact `D1 -> T1 -> D2` pending-interjection data loss (with
/// `compact_with_input` + demotion/disable) and `bd1 -> bt1 -> bd2` frame misattribution paths,
/// ensuring unabsorbed Desktop messages are rescued, delivered to the model, and emit accurate
/// `turn_started`/`turn_finished` frames with zero bogus `interjected` and no #134 regressions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_blocker2_d1_t1_d2_pending_interjected_rescue_and_frame_accuracy() {
    let temp = Temp::new();
    let other_user = USER + 702;
    let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
    let next_msg_id = Arc::new(AtomicI64::new(6200));
    let api = Arc::new(
        BotApi::start({
            let updates = updates.clone();
            let next_msg_id = next_msg_id.clone();
            move |call| match call.method.as_str() {
                "getUpdates" => {
                    let mut batch = Vec::new();
                    let mut q = updates.lock().unwrap();
                    while let Some(u) = q.pop_front() {
                        batch.push(u);
                    }
                    Some(BotReply::ok(json!(batch)))
                }
                "sendMessage" => Some(BotReply::ok(json!({
                    "message_id": next_msg_id.fetch_add(1, Ordering::SeqCst)
                }))),
                _ => Some(BotReply::normal(call)),
            }
        })
        .await,
    );

    let d1_entered = Arc::new(Notify::new());
    let d1_release = Arc::new(Notify::new());
    let compact_armed = Arc::new(AtomicBool::new(false));
    let compact_entered = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let bd1_entered = Arc::new(Notify::new());
    let bd1_release = Arc::new(Notify::new());
    let seen_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    struct R5B2Model {
        d1_entered: Arc<Notify>,
        d1_release: Arc<Notify>,
        compact_armed: Arc<AtomicBool>,
        compact_entered: Arc<Notify>,
        compact_release: Arc<Notify>,
        bd1_entered: Arc<Notify>,
        bd1_release: Arc<Notify>,
        seen_prompts: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl Model for R5B2Model {
        async fn complete(
            &self,
            request: &LlmRequest,
            _: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            if request.system.starts_with("Write a checkpoint") {
                if self.compact_armed.swap(false, Ordering::SeqCst) {
                    let waiter = self.compact_release.notified();
                    tokio::pin!(waiter);
                    waiter.as_mut().enable();
                    self.compact_entered.notify_one();
                    waiter.await;
                }
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "Checkpoint summary".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            let all_users: Vec<&str> = request
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::User(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect();
            let last = r4_last_user_text(request);
            self.seen_prompts
                .lock()
                .unwrap()
                .push(all_users.join(" | "));
            if last.contains("R5_SEED_BULK") {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: format!("BULK:{}", "x".repeat(100_000)),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("R5_D1_BIG") {
                self.d1_entered.notify_one();
                self.d1_release.notified().await;
                // Large final reply (no tool calls) so T1 triggers `compact_with_input` on `on_run_start`.
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: format!("D1_DONE:{}", "x".repeat(200_000)),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("R5_BD1_HOLD") {
                self.bd1_entered.notify_one();
                self.bd1_release.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "BD1_DONE".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: format!("ECHO:{last}"),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model: Arc<dyn Model> = Arc::new(R5B2Model {
        d1_entered: d1_entered.clone(),
        d1_release: d1_release.clone(),
        compact_armed: compact_armed.clone(),
        compact_entered: compact_entered.clone(),
        compact_release: compact_release.clone(),
        bd1_entered: bd1_entered.clone(),
        bd1_release: bd1_release.clone(),
        seen_prompts: seen_prompts.clone(),
    });
    let judge = RecordingJudge::new(|_| "continue".into());
    let mut h = Harness::start_hosted(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Auto,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // Seed 2 prior exchanges (~50k tokens) so D1 runs uncompacted and D1's large reply pushes the
    // topic past context_tokens for T1's `compact_with_input`.
    for i in 1..=2 {
        let id = format!("d_bulk_{i}");
        h.desktop_send(&id, &format!("R5_SEED_BULK_{i}")).await;
        h.find(|f| f["event"] == "turn_finished" && f["turn"] == id.as_str())
            .await;
    }
    h.wait_all_idle().await;

    // ── Path A: Original D1 -> T1 -> D2 + demotion during T1's compact_with_input ──
    h.desktop_send("d1", "R5_D1_BIG").await;
    time::timeout(TIMEOUT, d1_entered.notified())
        .await
        .expect("d1 should enter model");

    // Enqueue Telegram T1 behind D1 and wait until routed into D1.pending (👀 reaction).
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(1, USER, USER, 9201, "R5_T1_COMPACT", None));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(USER) && c.body["message_id"] == json!(9201)
    })
    .await;

    // Enqueue Desktop D2 behind T1 in D1.pending.
    h.desktop_send("d2", "R5_D2_MUST_NOT_DROP").await;
    // Wait until state reflects d2 queued (not prematurely interjected into d1!).
    let state_with_d2 = h.result("state", None).await;
    assert_eq!(
        state_with_d2["queued"], 1,
        "D2 behind T1 in D1.pending MUST be counted as queued, not prematurely interjected: {state_with_d2}"
    );

    // Release D1 -> finishes without absorbing [T1, D2]; T1 starts and enters compact_with_input!
    compact_armed.store(true, Ordering::SeqCst);
    d1_release.notify_one();
    time::timeout(TIMEOUT, compact_entered.notified())
        .await
        .expect("T1 should enter compact_with_input with D2 in T1.pending");

    // Demote Telegram [USER] -> [USER, OTHER] while T1 is blocked inside compact_with_input!
    let rev = h.result("channels", None).await["revision"].clone();
    h.result(
        "channel_update",
        Some(json!({
            "name": "telegram",
            "revision": rev,
            "enabled": true,
            "settings": {
                "token": TOKEN,
                "allowed_users": [USER, other_user],
                "api_base": api.base,
            }
        })),
    )
    .await;
    compact_release.notify_waiters();

    // Collect Desktop turn events until d2 finishes!
    let mut path_a_events = Vec::new();
    let d2_finished = time::timeout(TIMEOUT, async {
        loop {
            let f = h.read().await;
            if matches!(
                f["event"].as_str(),
                Some("turn_started" | "interjected" | "turn_finished")
            ) {
                path_a_events.push(f.clone());
                if f["event"] == "turn_finished" && f["turn"] == "d2" {
                    break f;
                }
            }
        }
    })
    .await
    .expect("D2 MUST be rescued and finish on Desktop after T1 demotion");
    assert_eq!(d2_finished["cancelled"], false);
    assert_eq!(d2_finished["text"], "ECHO:R5_D2_MUST_NOT_DROP");
    assert!(
        !path_a_events
            .iter()
            .any(|f| f["event"] == "interjected" && f["message_id"] == "d2"),
        "D2 MUST NOT emit bogus interjected(d1, d2): {path_a_events:?}"
    );
    assert!(
        path_a_events
            .iter()
            .any(|f| f["event"] == "turn_started" && f["turn"] == "d2"),
        "D2 MUST emit turn_started(d2): {path_a_events:?}"
    );
    assert!(
        seen_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("R5_D2_MUST_NOT_DROP")),
        "D2 MUST be seen and executed by the model"
    );
    h.wait_all_idle().await;
    assert_eq!(h.result("state", None).await["queued"], 0);
    assert!(
        h.server
            .app
            .topics
            .is_message_handled_in(OWNER_SPACE, DESKTOP_TAPE, "d2")
            .await
            .unwrap(),
        "ledger should accurately mark delivered d2 as handled"
    );

    // ── Path B: bd1 -> bt1 -> bd2 (no demotion, no compaction) — zero frame misattribution ──
    h.saved.clear();
    let rev2 = h.result("channels", None).await["revision"].clone();
    h.result(
        "channel_update",
        Some(json!({
            "name": "telegram",
            "revision": rev2,
            "enabled": true,
            "settings": {
                "token": TOKEN,
                "allowed_users": [USER],
                "api_base": api.base,
            }
        })),
    )
    .await;

    h.desktop_send("bd1", "R5_BD1_HOLD").await;
    time::timeout(TIMEOUT, bd1_entered.notified())
        .await
        .expect("bd1 should enter model");
    updates
        .lock()
        .unwrap()
        .push_back(tg_update_msg(2, USER, USER, 9202, "R5_BT1_MID", None));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(USER) && c.body["message_id"] == json!(9202)
    })
    .await;
    h.desktop_send("bd2", "R5_BD2_CLEAN_FRAMES").await;
    bd1_release.notify_one();

    let mut path_b_seq = Vec::new();
    let mut record_path_b = |f: &Value| -> bool {
        if matches!(
            f["event"].as_str(),
            Some("turn_started" | "interjected" | "turn_finished")
        ) {
            let turn = f["turn"].as_str().unwrap_or_default().to_owned();
            let msg = f["message_id"].as_str().map(str::to_owned);
            let ev = f["event"].as_str().unwrap().to_owned();
            if turn == "bd1" || turn == "bd2" || msg.as_deref() == Some("bd2") {
                path_b_seq.push((ev.clone(), turn.clone(), msg));
            }
            if ev == "turn_finished" && turn == "bd2" {
                return true;
            }
        }
        false
    };
    let mut done_b = false;
    while let Some(f) = h.saved.pop_front() {
        if record_path_b(&f) {
            done_b = true;
            break;
        }
    }
    if !done_b {
        time::timeout(TIMEOUT, async {
            loop {
                let f = h.read().await;
                if record_path_b(&f) {
                    break;
                }
            }
        })
        .await
        .expect("bd2 should complete cleanly");
    }
    assert_eq!(
        path_b_seq,
        vec![
            ("turn_started".into(), "bd1".into(), None),
            ("turn_finished".into(), "bd1".into(), None),
            ("turn_started".into(), "bd2".into(), None),
            ("turn_finished".into(), "bd2".into(), None),
        ],
        "bd1 -> bt1 -> bd2 MUST emit exact turn lifecycle frames with zero bogus interjected"
    );
    assert!(
        seen_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("R5_BT1_MID") && p.contains("R5_BD2_CLEAN_FRAMES")),
        "bt1 + absorbed bd2 MUST both reach the model while replying cleanly on Desktop turn bd2"
    );
    h.wait_all_idle().await;

    // ── Path C: D1 -> T1 -> D3 + Telegram DISABLE (`enabled: false`) during T1 compaction ──
    // Verify `cancel_prefix("telegram:")` ALSO rescues unabsorbed Desktop D3 without dropping it.
    for i in 1..=2 {
        let id = format!("d_bulk_c_{i}");
        h.desktop_send(&id, &format!("R5_SEED_BULK_C_{i}")).await;
        h.find(|f| f["event"] == "turn_finished" && f["turn"] == id.as_str())
            .await;
    }
    h.wait_all_idle().await;
    h.saved.clear();
    h.desktop_send("d1_c", "R5_D1_BIG").await;
    time::timeout(TIMEOUT, d1_entered.notified())
        .await
        .expect("d1_c should enter model");
    updates.lock().unwrap().push_back(tg_update_msg(
        3,
        USER,
        USER,
        9203,
        "R5_T1_DISABLE_COMPACT",
        None,
    ));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(USER) && c.body["message_id"] == json!(9203)
    })
    .await;
    h.desktop_send("d3", "R5_D3_AFTER_DISABLE").await;
    compact_armed.store(true, Ordering::SeqCst);
    d1_release.notify_one();
    time::timeout(TIMEOUT, compact_entered.notified())
        .await
        .expect("T1 in Path C should enter compact_with_input");
    let rev3 = h.result("channels", None).await["revision"].clone();
    h.result(
        "channel_update",
        Some(json!({
            "name": "telegram",
            "revision": rev3,
            "enabled": false,
            "settings": {
                "token": TOKEN,
                "allowed_users": [USER],
                "api_base": api.base,
            }
        })),
    )
    .await;
    compact_release.notify_waiters();
    let d3_finished = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d3")
        .await;
    assert_eq!(d3_finished["cancelled"], false);
    assert_eq!(d3_finished["text"], "ECHO:R5_D3_AFTER_DISABLE");
    assert!(
        seen_prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("R5_D3_AFTER_DISABLE")),
        "D3 MUST be rescued and delivered after Telegram disable"
    );
    h.wait_all_idle().await;
    h.close().await;
}

/// Round 5 Blocker #3: `allowed_users = []` ("留空时拒绝所有用户") MUST deny group chats
/// (`chat_id <= 0`) as well as private chats on both startup and hot-reload — stopping/blocking
/// group background tasks, closing open group approval cards and `Ask::ask_in_thread`, and
/// removing their inline keyboards — while preserving normal group chat operation when
/// `allowed_users` is non-empty.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_blocker3_empty_allowed_users_denies_group_tasks_and_prompts_on_startup_and_hot_reload()
{
    use crate::app::Ask;
    use crate::prompt_surface::PromptContext;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::time::{SystemTime, UNIX_EPOCH};

    let group_id: i64 = -500_123_456;
    let user2 = USER + 703;
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();

    // ── Part A: Startup with `allowed_users = []` MUST NOT run due group or private tasks ──
    {
        let temp = Temp::new();
        let next_msg_id = Arc::new(AtomicI64::new(6300));
        let api = Arc::new(
            BotApi::start({
                let next_msg_id = next_msg_id.clone();
                move |call| match call.method.as_str() {
                    "getUpdates" => Some(BotReply::ok(json!([]))),
                    "sendMessage" => Some(BotReply::ok(json!({
                        "message_id": next_msg_id.fetch_add(1, Ordering::SeqCst)
                    }))),
                    _ => Some(BotReply::normal(call)),
                }
            })
            .await,
        );
        // Pre-populate due tasks for both group chat and private chat.
        fs::write(
            temp.0.join("tasks.json"),
            json!({
                "next_id": 3,
                "tasks": [
                    {
                        "id": 1,
                        "origin": format!("telegram:{group_id}"),
                        "prompt": "GROUP_STARTUP_LEAK",
                        "created": now_unix.saturating_sub(60),
                        "start": "now",
                        "next": now_unix.saturating_sub(5),
                        "every_minutes": null
                    },
                    {
                        "id": 2,
                        "origin": format!("telegram:{USER}"),
                        "prompt": "PRIVATE_STARTUP_LEAK",
                        "created": now_unix.saturating_sub(60),
                        "start": "now",
                        "next": now_unix.saturating_sub(5),
                        "every_minutes": null
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let model_calls = Arc::new(AtomicUsize::new(0));
        let model = Arc::new(ClosureModel({
            let model_calls = model_calls.clone();
            move |req: &LlmRequest| {
                model_calls.fetch_add(1, Ordering::SeqCst);
                Ok(LlmResponse {
                    message: AssistantMessage {
                        content: format!("LEAKED:{}", r4_last_user_text(req)),
                        ..Default::default()
                    },
                    ..Default::default()
                })
            }
        }));
        let judge = RecordingJudge::new(|_| "new".into());
        let mut h = Harness::start_hosted(
            &temp,
            model,
            judge,
            api.clone(),
            vec![],
            false,
            ApprovalMode::Auto,
        )
        .await;
        h.find(|f| f["event"] == "channel" && f["state"] == "running")
            .await;
        time::sleep(Duration::from_millis(350)).await;
        assert_eq!(
            model_calls.load(Ordering::SeqCst),
            0,
            "startup with allowed_users=[] MUST NOT execute group or private tasks"
        );
        assert!(
            api.records("sendMessage").is_empty(),
            "startup with allowed_users=[] MUST NOT send any group or private Telegram messages (count={})",
            api.records("sendMessage").len()
        );
        h.close().await;
    }

    // ── Part B & C: Hot-reload [USER, USER2] -> [] closes group card/Ask + blocks group task,
    //    and non-empty allowlist [USER, USER2] / [USER2] preserves normal group chats! ──
    {
        let temp = Temp::new();
        let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
        let next_msg_id = Arc::new(AtomicI64::new(6400));
        let api = Arc::new(
            BotApi::start({
                let updates = updates.clone();
                let next_msg_id = next_msg_id.clone();
                move |call| match call.method.as_str() {
                    "getUpdates" => {
                        let mut batch = Vec::new();
                        let mut q = updates.lock().unwrap();
                        while let Some(u) = q.pop_front() {
                            batch.push(u);
                        }
                        Some(BotReply::ok(json!(batch)))
                    }
                    "sendMessage" => Some(BotReply::ok(json!({
                        "message_id": next_msg_id.fetch_add(1, Ordering::SeqCst)
                    }))),
                    _ => Some(BotReply::normal(call)),
                }
            })
            .await,
        );

        let group_task_entered = Arc::new(Notify::new());
        let group_task_release = Arc::new(Notify::new());
        let shell_marker = temp.0.join("home").join("r5_b3_group_shell.marker");

        struct R5B3Model {
            group_task_entered: Arc<Notify>,
            group_task_release: Arc<Notify>,
            shell_marker: PathBuf,
        }
        #[async_trait]
        impl Model for R5B3Model {
            async fn complete(
                &self,
                request: &LlmRequest,
                _: &mut (dyn FnMut(Delta) + Send),
            ) -> Result<LlmResponse, BoxError> {
                let last = r4_last_user_text(request);
                let has_call = |name: &str| {
                    request.messages.iter().any(|m| {
                        matches!(m, Message::Assistant(a) if a.tool_calls.iter().any(|tc| tc.name == name))
                    })
                };
                if last.contains("START_GROUP_BG_TASK") && !has_call("task_create") {
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            tool_calls: vec![ToolCall {
                                id: "call-r5-grp-task".into(),
                                name: "task_create".into(),
                                arguments: json!({
                                    "prompt": "GROUP_BG_TASK_LIVE"
                                }),
                            }],
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                if last.contains("START_GROUP_BG_TASK") {
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            content: "GROUP_TASK_SCHEDULED".into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                if last.contains("OPEN_GROUP_APPROVAL") {
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            tool_calls: vec![ToolCall {
                                id: "call-r5-grp-shell".into(),
                                name: "shell".into(),
                                arguments: json!({
                                    "command": format!("touch {}", self.shell_marker.display())
                                }),
                            }],
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                if last.contains("GROUP_BG_TASK_LIVE") {
                    self.group_task_entered.notify_one();
                    self.group_task_release.notified().await;
                    return Ok(LlmResponse {
                        message: AssistantMessage {
                            content: "GROUP_LEAK_AFTER_EMPTY_ALLOWLIST".into(),
                            ..Default::default()
                        },
                        ..Default::default()
                    });
                }
                Ok(LlmResponse {
                    message: AssistantMessage {
                        content: format!("GROUP_OK:{last}"),
                        ..Default::default()
                    },
                    ..Default::default()
                })
            }
        }

        let model: Arc<dyn Model> = Arc::new(R5B3Model {
            group_task_entered: group_task_entered.clone(),
            group_task_release: group_task_release.clone(),
            shell_marker: shell_marker.clone(),
        });
        let judge = RecordingJudge::new(|input| {
            if judge_input(input).contains("START_GROUP_BG_TASK") {
                "new".into()
            } else {
                "continue".into()
            }
        });
        let mut h = Harness::start_hosted(
            &temp,
            model,
            judge,
            api.clone(),
            vec![USER, user2],
            true,
            ApprovalMode::Ask,
        )
        .await;
        h.find(|f| f["event"] == "channel" && f["state"] == "running")
            .await;

        // 1. Verify group chat works normally under non-empty allowlist [USER, user2].
        updates.lock().unwrap().push_back(tg_update_msg(
            1,
            group_id,
            USER,
            9301,
            "@ExampleBot 群聊正常验证",
            None,
        ));
        api.wait("sendMessage", |c| {
            c.body["chat_id"] == json!(group_id)
                && c.body["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("GROUP_OK:"))
        })
        .await;
        h.wait_all_idle().await;

        // 2. Open a group approval card AND a group `Ask::ask_in_thread` AND a running group task.
        updates.lock().unwrap().push_back(tg_update_msg(
            2,
            group_id,
            USER,
            9302,
            "@ExampleBot OPEN_GROUP_APPROVAL",
            None,
        ));
        api.wait("sendMessage", |c| {
            c.body["chat_id"] == json!(group_id)
                && c.body
                    .get("reply_markup")
                    .and_then(|m| m.get("inline_keyboard"))
                    .is_some()
        })
        .await;

        let group_channel = format!("telegram:{group_id}");
        let ask_task = {
            let owners = h.owners.clone();
            let group_channel = group_channel.clone();
            tokio::spawn(async move {
                owners
                    .ask_in_thread(
                        &group_channel,
                        None,
                        "Group secret input?",
                        &PromptContext::default(),
                    )
                    .await
            })
        };
        api.wait("sendMessage", |c| {
            c.body["chat_id"] == json!(group_id)
                && c.body["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Group secret input?"))
        })
        .await;

        // Schedule a due group background task via the real `task_create` tool and wait until it starts.
        updates.lock().unwrap().push_back(tg_update_msg(
            3,
            group_id,
            USER,
            9304,
            "@ExampleBot START_GROUP_BG_TASK",
            None,
        ));
        time::timeout(TIMEOUT, group_task_entered.notified())
            .await
            .expect("group background task should start while allowlist is non-empty");

        // 3. Hot-reload `allowed_users = []`!
        let rev = h.result("channels", None).await["revision"].clone();
        h.result(
            "channel_update",
            Some(json!({
                "name": "telegram",
                "revision": rev,
                "enabled": true,
                "settings": {
                    "token": TOKEN,
                    "allowed_users": [],
                    "api_base": api.base,
                }
            })),
        )
        .await;
        group_task_release.notify_one();

        // Group Ask::ask_in_thread MUST abort immediately with Err.
        let ask_res = time::timeout(TIMEOUT, ask_task)
            .await
            .expect("group Ask::ask_in_thread MUST abort when allowed_users becomes []")
            .unwrap();
        assert!(
            ask_res.is_err(),
            "group Ask::ask_in_thread must fail closed on empty allowlist: {ask_res:?}"
        );

        // Both open group prompts (approval card + Ask) MUST have keyboards removed!
        time::timeout(TIMEOUT, async {
            loop {
                let removed = api.matching("editMessageReplyMarkup", |c| {
                    c.body["chat_id"] == json!(group_id)
                });
                if removed >= 2 {
                    break;
                }
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("both group approval card and Ask keyboards must be removed on empty allowlist");

        time::sleep(Duration::from_millis(200)).await;
        assert!(
            !api.records("sendMessage").iter().any(|c| {
                c.body["chat_id"] == json!(group_id)
                    && c.body["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("GROUP_LEAK_AFTER_EMPTY_ALLOWLIST"))
            }),
            "group background task MUST NOT deliver output after allowed_users=[]"
        );
        assert!(
            !shell_marker.exists(),
            "cancelled group approval MUST NOT execute shell command"
        );

        // 4. Hot-reload `[] -> [user2]` restores legitimate group chats cleanly!
        let rev2 = h.result("channels", None).await["revision"].clone();
        h.result(
            "channel_update",
            Some(json!({
                "name": "telegram",
                "revision": rev2,
                "enabled": true,
                "settings": {
                    "token": TOKEN,
                    "allowed_users": [user2],
                    "api_base": api.base,
                }
            })),
        )
        .await;
        updates.lock().unwrap().push_back(tg_update_msg(
            4,
            group_id,
            user2,
            9305,
            "@ExampleBot 恢复后群聊正常",
            None,
        ));
        api.wait("sendMessage", |c| {
            c.body["chat_id"] == json!(group_id)
                && c.body["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("恢复后群聊正常"))
        })
        .await;
        h.wait_all_idle().await;
        h.close().await;
    }
}

/// Round 5 Defect #4: in a multi-user group `[U1, U2, U3] -> [U2, U3]`, removing `U1` while `U1`
/// is blocked in a slow routing judge (or clarification resolver) holding `route_lock` MUST wake
/// `wait_scope_invalidated` via `allowlist_rx` immediately, dropping `route_lock` so `U2` receives
/// its reply before `U1`'s slow judge ever responds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r5_defect4_group_revoked_speaker_releases_route_lock_immediately() {
    let temp = Temp::new();
    let group_id: i64 = -500_777_888;
    let u1 = USER;
    let u2 = USER + 704;
    let u3 = USER + 705;
    let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
    let next_msg_id = Arc::new(AtomicI64::new(6500));
    let api = Arc::new(
        BotApi::start({
            let updates = updates.clone();
            let next_msg_id = next_msg_id.clone();
            move |call| match call.method.as_str() {
                "getUpdates" => {
                    let mut batch = Vec::new();
                    let mut q = updates.lock().unwrap();
                    while let Some(u) = q.pop_front() {
                        batch.push(u);
                    }
                    Some(BotReply::ok(json!(batch)))
                }
                "sendMessage" => Some(BotReply::ok(json!({
                    "message_id": next_msg_id.fetch_add(1, Ordering::SeqCst)
                }))),
                _ => Some(BotReply::normal(call)),
            }
        })
        .await,
    );

    let u1_judge_entered = Arc::new(Notify::new());
    let u1_judge_release = Arc::new(Notify::new());
    let seen_prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    struct R5D4Judge {
        u1_entered: Arc<Notify>,
        u1_release: Arc<Notify>,
    }
    #[async_trait]
    impl Model for R5D4Judge {
        async fn complete(
            &self,
            request: &LlmRequest,
            _: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            if request.system.starts_with("Give this topic a title") {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "群聊话题".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            let input = judge_input(request);
            if input.contains("U1_SLOW_ROUTE") {
                self.u1_entered.notify_one();
                self.u1_release.notified().await;
            }
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: "continue".into(),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model = Arc::new(ClosureModel({
        let seen_prompts = seen_prompts.clone();
        move |req: &LlmRequest| {
            let last = r4_last_user_text(req);
            seen_prompts.lock().unwrap().push(last.clone());
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: format!("GROUP_REPLY:{last}"),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }));
    let judge: Arc<dyn Model> = Arc::new(R5D4Judge {
        u1_entered: u1_judge_entered.clone(),
        u1_release: u1_judge_release.clone(),
    });
    let mut h = Harness::start_hosted(
        &temp,
        model,
        judge,
        api.clone(),
        vec![u1, u2, u3],
        false,
        ApprovalMode::Auto,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // 1. Seed one topic in the group so subsequent messages invoke the routing judge.
    updates.lock().unwrap().push_back(tg_update_msg(
        1,
        group_id,
        u2,
        9401,
        "@ExampleBot 群聊种子话题",
        None,
    ));
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(group_id)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("群聊种子话题"))
    })
    .await;
    h.wait_all_idle().await;

    // 2. U1 sends a message that blocks inside the routing judge while holding `route_lock`.
    updates.lock().unwrap().push_back(tg_update_msg(
        2,
        group_id,
        u1,
        9402,
        "@ExampleBot U1_SLOW_ROUTE",
        None,
    ));
    time::timeout(TIMEOUT, u1_judge_entered.notified())
        .await
        .expect("U1 should enter slow routing judge holding route_lock");

    // 3. Legitimate peer U2 sends a message in the same group (waiting behind route_lock).
    updates.lock().unwrap().push_back(tg_update_msg(
        3,
        group_id,
        u2,
        9403,
        "@ExampleBot U2_PEER_MUST_PROCEED",
        None,
    ));

    // 4. Narrow allowlist [U1, U2, U3] -> [U2, U3] (policy single_owner stays None, group stays connected!).
    let rev = h.result("channels", None).await["revision"].clone();
    h.result(
        "channel_update",
        Some(json!({
            "name": "telegram",
            "revision": rev,
            "enabled": true,
            "settings": {
                "token": TOKEN,
                "allowed_users": [u2, u3],
                "api_base": api.base,
            }
        })),
    )
    .await;

    // 5. WITHOUT ever releasing `u1_judge_release`, U1 MUST exit immediately and U2 MUST get its reply!
    time::timeout(Duration::from_secs(2), async {
        api.wait("sendMessage", |c| {
            c.body["chat_id"] == json!(group_id)
                && c.body["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("U2_PEER_MUST_PROCEED"))
        })
        .await;
    })
    .await
    .expect("U2 MUST receive reply promptly before U1's slow judge ever finishes");

    // Release U1's judge handle afterwards just for tidy teardown, then verify U1 never ran.
    u1_judge_release.notify_one();
    h.wait_all_idle().await;
    assert!(
        seen_prompts
            .lock()
            .unwrap()
            .iter()
            .all(|p| !p.contains("U1_SLOW_ROUTE")),
        "revoked U1 MUST NOT reach the model: {:?}",
        seen_prompts.lock().unwrap()
    );
    assert!(
        !api.records("sendMessage").iter().any(|c| {
            c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("U1_SLOW_ROUTE"))
        }),
        "revoked U1 MUST NOT receive any reply"
    );

    h.close().await;
}

/// Round 6 Blocker: `RunningTurn::receive` MUST require every preceding pending message to have
/// `channel == active_channel && interjected_emitted == true` before emitting immediate
/// `interjected`, preserving FIFO order, absorption/fallback, single-turn `stop`, full `stop`,
/// ledger consistency, and pure-Desktop immediate `interjected` across demotion, disable,
/// Telegram `/stop`, and non-stripped cross-channel queues.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6_pending_prefix_invariant_across_strip_absorption_fallback_and_stop() {
    let temp = Temp::new();
    let other_user = USER + 806;
    let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
    let next_msg_id = Arc::new(AtomicI64::new(6600));
    let api = Arc::new(
        BotApi::start({
            let updates = updates.clone();
            let next_msg_id = next_msg_id.clone();
            move |call| match call.method.as_str() {
                "getUpdates" => {
                    let mut batch = Vec::new();
                    let mut q = updates.lock().unwrap();
                    while let Some(u) = q.pop_front() {
                        batch.push(u);
                    }
                    Some(BotReply::ok(json!(batch)))
                }
                "sendMessage" => Some(BotReply::ok(json!({
                    "message_id": next_msg_id.fetch_add(1, Ordering::SeqCst)
                }))),
                _ => Some(BotReply::normal(call)),
            }
        })
        .await,
    );

    let hold_entered = Arc::new(Notify::new());
    let hold_release = Arc::new(Notify::new());
    let seen_batches: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));

    struct R6Model {
        hold_entered: Arc<Notify>,
        hold_release: Arc<Notify>,
        seen_batches: Arc<Mutex<Vec<Vec<String>>>>,
    }

    #[async_trait]
    impl Model for R6Model {
        async fn complete(
            &self,
            request: &LlmRequest,
            _: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let users: Vec<String> = request
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::User(t) => Some(t.clone()),
                    _ => None,
                })
                .collect();
            let last = users.last().cloned().unwrap_or_default();
            let after_tool = matches!(request.messages.last(), Some(Message::Tool(_)));
            let step_users: Vec<String> = request
                .messages
                .iter()
                .rev()
                .take_while(|m| !matches!(m, Message::Assistant(_)))
                .filter_map(|m| match m {
                    Message::User(t) => Some(t.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            self.seen_batches.lock().unwrap().push(step_users);

            if last.contains("R6_HOLD_STEP1_TOOL") && !after_tool {
                let waiter = self.hold_release.notified();
                tokio::pin!(waiter);
                waiter.as_mut().enable();
                self.hold_entered.notify_one();
                waiter.await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call("task_list", json!({}))],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("R6_HOLD_SINGLE") {
                let waiter = self.hold_release.notified();
                tokio::pin!(waiter);
                waiter.as_mut().enable();
                self.hold_entered.notify_one();
                waiter.await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: format!("DONE_SINGLE:{last}"),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: format!("ECHO:{last}"),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let model: Arc<dyn Model> = Arc::new(R6Model {
        hold_entered: hold_entered.clone(),
        hold_release: hold_release.clone(),
        seen_batches: seen_batches.clone(),
    });
    let judge = RecordingJudge::new(|_| "continue".into());
    let mut h = Harness::start_hosted(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER],
        false,
        ApprovalMode::Ask,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // Seed shared OWNER_SPACE topic #1.
    h.desktop_send("r6_seed", "R6_SEED_TOPIC").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "r6_seed")
        .await;
    h.wait_all_idle().await;

    let next_update_id = AtomicI64::new(1);
    let next_tg_msg = AtomicI64::new(9600);

    async fn set_tg(
        h: &mut Harness,
        api: &BotApi,
        enabled: bool,
        users: Vec<i64>,
        wait_running: bool,
    ) {
        let rev = h.result("channels", None).await["revision"].clone();
        h.result(
            "channel_update",
            Some(json!({
                "name": "telegram",
                "revision": rev,
                "enabled": enabled,
                "settings": {
                    "token": TOKEN,
                    "allowed_users": users,
                    "api_base": api.base,
                }
            })),
        )
        .await;
        if wait_running {
            h.find(|f| {
                f["event"] == "channel" && f["name"] == "telegram" && f["state"] == "running"
            })
            .await;
        }
    }

    fn record_lifecycle(f: &Value, out: &mut Vec<(String, String, Option<String>, Option<bool>)>) {
        if let Some(ev) = f["event"].as_str()
            && matches!(ev, "turn_started" | "interjected" | "turn_finished")
        {
            out.push((
                ev.to_owned(),
                f["turn"].as_str().unwrap_or_default().to_owned(),
                f["message_id"].as_str().map(str::to_owned),
                f["cancelled"].as_bool(),
            ));
        }
    }

    // ── Path 1: Demotion strips T1 ([USER] -> [USER, OTHER]) + single-step D1 fallback ──
    h.saved.clear();
    seen_batches.lock().unwrap().clear();
    h.desktop_send("a1", "R6_HOLD_SINGLE_A1").await;
    time::timeout(TIMEOUT, hold_entered.notified())
        .await
        .expect("a1 should enter model");
    let t1_mid = next_tg_msg.fetch_add(1, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        t1_mid,
        "R6_T1_STRIP_DEMOTE",
        None,
    ));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(USER) && c.body["message_id"] == json!(t1_mid)
    })
    .await;
    h.desktop_send("a2", "R6_A2_FIRST").await;
    // Demote -> strips T1 from a1.pending, leaving [a2] with interjected_emitted=false.
    set_tg(&mut h, &api, true, vec![USER, other_user], false).await;
    h.desktop_send("a3", "R6_A3_AFTER_STRIP").await;

    // Mid-flight: a3 MUST NOT jump ahead of a2 with interjected(a1, a3); queued MUST be 2.
    let state_a = h.result("state", None).await;
    assert_eq!(state_a["queued"], 2, "both a2 and a3 must remain queued");
    assert!(
        !h.saved
            .iter()
            .any(|f| f["event"] == "interjected" && f["turn"] == "a1"),
        "a3 MUST NOT emit out-of-order interjected(a1, a3): {:?}",
        h.saved
    );

    hold_release.notify_one();
    let mut frames_a = Vec::new();
    let mut done_a = false;
    while let Some(f) = h.saved.pop_front() {
        record_lifecycle(&f, &mut frames_a);
        if f["event"] == "turn_finished" && f["turn"] == "a2" {
            done_a = true;
            break;
        }
    }
    if !done_a {
        time::timeout(TIMEOUT, async {
            loop {
                let f = h.read().await;
                record_lifecycle(&f, &mut frames_a);
                if f["event"] == "turn_finished" && f["turn"] == "a2" {
                    break;
                }
            }
        })
        .await
        .expect("a2+a3 fallback turn should finish cleanly");
    }
    assert_eq!(
        frames_a,
        vec![
            ("turn_started".into(), "a1".into(), None, None),
            ("turn_finished".into(), "a1".into(), None, Some(false)),
            ("turn_started".into(), "a2".into(), None, None),
            ("interjected".into(), "a2".into(), Some("a3".into()), None),
            ("turn_finished".into(), "a2".into(), None, Some(false)),
        ],
        "Path 1 MUST emit zero interjected on a1 and exactly one interjected(a2, a3)"
    );
    h.wait_all_idle().await;
    {
        let batches = seen_batches.lock().unwrap();
        assert!(
            !batches
                .iter()
                .flatten()
                .any(|m| m.contains("R6_T1_STRIP_DEMOTE")),
            "stripped T1 MUST NOT reach model: {batches:?}"
        );
        let a2_batch = batches
            .iter()
            .find(|b| b.iter().any(|m| m.contains("R6_A2_FIRST")))
            .expect("a2 must reach model");
        let pos_a2 = a2_batch
            .iter()
            .position(|m| m.contains("R6_A2_FIRST"))
            .unwrap();
        let pos_a3 = a2_batch
            .iter()
            .position(|m| m.contains("R6_A3_AFTER_STRIP"))
            .expect("a3 must be absorbed in FIFO order behind a2");
        assert!(pos_a2 < pos_a3, "FIFO order a2 before a3: {a2_batch:?}");
    }
    for id in ["a1", "a2", "a3"] {
        assert!(
            h.server
                .app
                .topics
                .is_message_handled_in(OWNER_SPACE, DESKTOP_TAPE, id)
                .await
                .unwrap(),
            "ledger should mark {id} handled"
        );
    }

    // ── Path 2: Telegram `/stop` strips T1 + multi-step D1 step-2 FIFO absorption of D2, D3 ──
    set_tg(&mut h, &api, true, vec![USER], false).await;
    h.saved.clear();
    seen_batches.lock().unwrap().clear();
    h.desktop_send("s1", "R6_HOLD_STEP1_TOOL_S1").await;
    time::timeout(TIMEOUT, hold_entered.notified())
        .await
        .expect("s1 should enter step 1");
    let t2_mid = next_tg_msg.fetch_add(1, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        t2_mid,
        "R6_T1_STRIP_TG_STOP",
        None,
    ));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(USER) && c.body["message_id"] == json!(t2_mid)
    })
    .await;
    h.desktop_send("s2", "R6_S2_FIFO").await;
    // Strip T1 via Telegram `/stop` while s1 is running on Desktop.
    let stop_mid = next_tg_msg.fetch_add(1, Ordering::SeqCst);
    let prev_sends = api.records("sendMessage").len();
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        stop_mid,
        "/stop",
        None,
    ));
    time::timeout(TIMEOUT, async {
        loop {
            if api.records("sendMessage").len() > prev_sends {
                break;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Telegram /stop should acknowledge stripping T1");
    h.desktop_send("s3", "R6_S3_FIFO").await;

    let state_s = h.result("state", None).await;
    assert_eq!(
        state_s["queued"], 2,
        "both s2 and s3 must stay queued before step 2"
    );
    assert!(
        !h.saved
            .iter()
            .any(|f| f["event"] == "interjected" && f["turn"] == "s1"),
        "s3 MUST NOT emit premature interjected(s1, s3) before step 2 absorption"
    );

    hold_release.notify_one();
    let mut frames_s = Vec::new();
    let mut done_s = false;
    while let Some(f) = h.saved.pop_front() {
        record_lifecycle(&f, &mut frames_s);
        if f["event"] == "turn_finished" && f["turn"] == "s1" {
            done_s = true;
            break;
        }
    }
    if !done_s {
        time::timeout(TIMEOUT, async {
            loop {
                let f = h.read().await;
                record_lifecycle(&f, &mut frames_s);
                if f["event"] == "turn_finished" && f["turn"] == "s1" {
                    break;
                }
            }
        })
        .await
        .expect("s1 should absorb s2 & s3 on step 2 and finish");
    }
    assert_eq!(
        frames_s,
        vec![
            ("turn_started".into(), "s1".into(), None, None),
            ("interjected".into(), "s1".into(), Some("s2".into()), None),
            ("interjected".into(), "s1".into(), Some("s3".into()), None),
            ("turn_finished".into(), "s1".into(), None, Some(false)),
        ],
        "Path 2 MUST emit FIFO interjected(s1, s2) then interjected(s1, s3) upon step-2 absorption"
    );
    h.wait_all_idle().await;
    {
        let batches = seen_batches.lock().unwrap();
        assert!(
            !batches
                .iter()
                .flatten()
                .any(|m| m.contains("R6_T1_STRIP_TG_STOP")),
            "Telegram /stop-stripped T1 MUST NOT reach model"
        );
        let step2 = batches
            .iter()
            .find(|b| b.iter().any(|m| m.contains("R6_S2_FIFO")))
            .expect("step 2 must see s2");
        let pos_s2 = step2.iter().position(|m| m.contains("R6_S2_FIFO")).unwrap();
        let pos_s3 = step2
            .iter()
            .position(|m| m.contains("R6_S3_FIFO"))
            .expect("step 2 must see s3");
        assert!(
            pos_s2 < pos_s3,
            "step 2 must receive s2 before s3: {step2:?}"
        );
    }

    // ── Path 3: Disable Telegram (`enabled: false`) strips T1 + stop(turn=b3) + stop({}) ──
    h.saved.clear();
    seen_batches.lock().unwrap().clear();
    h.desktop_send("b1", "R6_HOLD_SINGLE_B1").await;
    time::timeout(TIMEOUT, hold_entered.notified())
        .await
        .expect("b1 should enter model");
    let t3_mid = next_tg_msg.fetch_add(1, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        t3_mid,
        "R6_T1_STRIP_DISABLE",
        None,
    ));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(USER) && c.body["message_id"] == json!(t3_mid)
    })
    .await;
    h.desktop_send("b2", "R6_B2_NEVER_RUN").await;
    // Strip T1 by disabling Telegram (`cancel_prefix("telegram:")`).
    set_tg(&mut h, &api, false, vec![USER], false).await;
    h.desktop_send("b3", "R6_B3_SINGLE_STOP").await;
    h.desktop_send("b4", "R6_B4_FULL_STOP").await;

    let state_b = h.result("state", None).await;
    assert_eq!(state_b["queued"], 3, "b2, b3, b4 must all be queued");
    assert!(
        !h.saved.iter().any(|f| f["event"] == "interjected"),
        "ZERO premature interjected before stop: {:?}",
        h.saved
    );

    // Single-item stop(turn="b3") MUST cancel b3 and emit turn_finished(b3, cancelled=true).
    let stop_b3 = h.result("stop", Some(json!({"turn": "b3"}))).await;
    assert_eq!(stop_b3["stopped"], json!(["b3"]));
    let b3_fin = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "b3")
        .await;
    assert_eq!(b3_fin["cancelled"], true);
    assert_eq!(h.result("state", None).await["queued"], 2);

    // Full stop({}) MUST return ["b1", "b2", "b4"] and emit turn_finished(cancelled=true) for ALL.
    let stop_all = h.result("stop", Some(json!({}))).await;
    assert_eq!(stop_all["stopped"], json!(["b1", "b2", "b4"]));
    hold_release.notify_waiters();
    for id in ["b1", "b2", "b4"] {
        let fin = h
            .find(|f| f["event"] == "turn_finished" && f["turn"] == id)
            .await;
        assert_eq!(
            fin["cancelled"], true,
            "full stop must emit turn_finished(cancelled=true) for {id}"
        );
    }
    h.wait_all_idle().await;
    assert_eq!(h.result("state", None).await["queued"], 0);
    {
        let batches = seen_batches.lock().unwrap();
        for forbidden in [
            "R6_B2_NEVER_RUN",
            "R6_B3_SINGLE_STOP",
            "R6_B4_FULL_STOP",
            "R6_T1_STRIP_DISABLE",
        ] {
            assert!(
                !batches.iter().flatten().any(|m| m.contains(forbidden)),
                "cancelled {forbidden} MUST NOT reach model"
            );
        }
    }

    // ── Path 4: Non-stripped T1 (D1 -> T1 -> D2 -> D3) + stop(turn=n3) + Desktop stop({}) rescues T1 ──
    set_tg(&mut h, &api, true, vec![USER], true).await;
    h.saved.clear();
    seen_batches.lock().unwrap().clear();
    h.desktop_send("n1", "R6_HOLD_SINGLE_N1").await;
    time::timeout(TIMEOUT, hold_entered.notified())
        .await
        .expect("n1 should enter model");
    let t4_mid = next_tg_msg.fetch_add(1, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        t4_mid,
        "R6_T1_SURVIVES_DESKTOP_STOP",
        None,
    ));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(USER) && c.body["message_id"] == json!(t4_mid)
    })
    .await;
    h.desktop_send("n2", "R6_N2_STOP_ALL").await;
    h.desktop_send("n3", "R6_N3_STOP_ONE").await;

    assert_eq!(h.result("state", None).await["queued"], 2);
    assert!(!h.saved.iter().any(|f| f["event"] == "interjected"));
    let stop_n3 = h.result("stop", Some(json!({"turn": "n3"}))).await;
    assert_eq!(stop_n3["stopped"], json!(["n3"]));
    let n3_fin = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "n3")
        .await;
    assert_eq!(n3_fin["cancelled"], true);

    let stop_n_all = h.result("stop", Some(json!({}))).await;
    assert_eq!(stop_n_all["stopped"], json!(["n1", "n2"]));
    hold_release.notify_waiters();
    for id in ["n1", "n2"] {
        let fin = h
            .find(|f| f["event"] == "turn_finished" && f["turn"] == id)
            .await;
        assert_eq!(fin["cancelled"], true);
    }
    // Non-stripped Telegram T1 MUST be rescued and delivered to Telegram!
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(USER)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("ECHO:R6_T1_SURVIVES_DESKTOP_STOP"))
    })
    .await;
    h.wait_all_idle().await;

    // ── Path 5: Non-stripped T1 (D1 -> T1 -> D2 -> D3) + normal finish (exact FIFO & frames) ──
    h.saved.clear();
    seen_batches.lock().unwrap().clear();
    h.desktop_send("m1", "R6_HOLD_SINGLE_M1").await;
    time::timeout(TIMEOUT, hold_entered.notified())
        .await
        .expect("m1 should enter model");
    let t5_mid = next_tg_msg.fetch_add(1, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        t5_mid,
        "R6_T1_NORMAL_ORDER",
        None,
    ));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(USER) && c.body["message_id"] == json!(t5_mid)
    })
    .await;
    h.desktop_send("m2", "R6_M2_NORMAL_ORDER").await;
    h.desktop_send("m3", "R6_M3_NORMAL_ORDER").await;
    assert_eq!(h.result("state", None).await["queued"], 2);
    assert!(!h.saved.iter().any(|f| f["event"] == "interjected"));
    hold_release.notify_one();

    let mut frames_m = Vec::new();
    let mut done_m = false;
    while let Some(f) = h.saved.pop_front() {
        record_lifecycle(&f, &mut frames_m);
        if f["event"] == "turn_finished" && f["turn"] == "m2" {
            done_m = true;
            break;
        }
    }
    if !done_m {
        time::timeout(TIMEOUT, async {
            loop {
                let f = h.read().await;
                record_lifecycle(&f, &mut frames_m);
                if f["event"] == "turn_finished" && f["turn"] == "m2" {
                    break;
                }
            }
        })
        .await
        .expect("m2+m3 turn should finish cleanly after m1");
    }
    assert_eq!(
        frames_m,
        vec![
            ("turn_started".into(), "m1".into(), None, None),
            ("turn_finished".into(), "m1".into(), None, Some(false)),
            ("turn_started".into(), "m2".into(), None, None),
            ("interjected".into(), "m2".into(), Some("m3".into()), None),
            ("turn_finished".into(), "m2".into(), None, Some(false)),
        ],
        "Path 5 MUST deliver m1, then switch from T1 to m2 with single interjected(m2, m3)"
    );
    h.wait_all_idle().await;
    {
        let batches = seen_batches.lock().unwrap();
        let combined = batches
            .iter()
            .find(|b| b.iter().any(|m| m.contains("R6_T1_NORMAL_ORDER")))
            .expect("T1 + m2 + m3 must reach model together");
        let p_t1 = combined
            .iter()
            .position(|m| m.contains("R6_T1_NORMAL_ORDER"))
            .unwrap();
        let p_m2 = combined
            .iter()
            .position(|m| m.contains("R6_M2_NORMAL_ORDER"))
            .unwrap();
        let p_m3 = combined
            .iter()
            .position(|m| m.contains("R6_M3_NORMAL_ORDER"))
            .unwrap();
        assert!(
            p_t1 < p_m2 && p_m2 < p_m3,
            "exact FIFO T1 < m2 < m3: {combined:?}"
        );
    }

    // ── Path 6: Pure Desktop immediate interjected contract sanity (D1 -> D2 -> D3) ──
    h.saved.clear();
    h.desktop_send("p1", "R6_HOLD_STEP1_TOOL_P1").await;
    time::timeout(TIMEOUT, hold_entered.notified())
        .await
        .expect("p1 should enter step 1");
    h.desktop_send("p2", "R6_P2_IMMEDIATE").await;
    let p2_int = h
        .find(|f| f["event"] == "interjected" && f["turn"] == "p1" && f["message_id"] == "p2")
        .await;
    assert_eq!(p2_int["message_id"], "p2");
    h.desktop_send("p3", "R6_P3_IMMEDIATE").await;
    let p3_int = h
        .find(|f| f["event"] == "interjected" && f["turn"] == "p1" && f["message_id"] == "p3")
        .await;
    assert_eq!(p3_int["message_id"], "p3");
    assert_eq!(h.result("state", None).await["queued"], 0);
    hold_release.notify_one();
    let p1_fin = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "p1")
        .await;
    assert_eq!(p1_fin["cancelled"], false);
    h.wait_all_idle().await;

    // ── Path 7: Mixed prefix P + suffix S (q1 -> q2(immediate) -> T1 -> q3 -> [strip T1] -> q4) ──
    h.saved.clear();
    seen_batches.lock().unwrap().clear();
    h.desktop_send("q1", "R6_HOLD_STEP1_TOOL_Q1").await;
    time::timeout(TIMEOUT, hold_entered.notified())
        .await
        .expect("q1 should enter step 1");
    // q2 enters prefix P -> immediate interjected(q1, q2), queued == 0.
    h.desktop_send("q2", "R6_Q2_PREFIX").await;
    let q2_int = h
        .find(|f| f["event"] == "interjected" && f["turn"] == "q1" && f["message_id"] == "q2")
        .await;
    assert_eq!(q2_int["message_id"], "q2");
    assert_eq!(h.result("state", None).await["queued"], 0);
    // T1 enters suffix S, followed by q3 in suffix S.
    let t7_mid = next_tg_msg.fetch_add(1, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        t7_mid,
        "R6_T1_STRIP_MIXED",
        None,
    ));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(USER) && c.body["message_id"] == json!(t7_mid)
    })
    .await;
    h.desktop_send("q3", "R6_Q3_SUFFIX").await;
    // Strip T1 via demotion -> pending is now [q2(true), q3(false)].
    set_tg(&mut h, &api, true, vec![USER, other_user], false).await;
    // q4 arrives -> MUST stay in suffix S (NOT jump ahead of q3!).
    h.desktop_send("q4", "R6_Q4_AFTER_STRIP").await;
    assert_eq!(
        h.result("state", None).await["queued"],
        2,
        "q3 and q4 must be queued while q2 is already in prefix P"
    );
    assert!(
        !h.saved
            .iter()
            .any(|f| f["event"] == "interjected" && f["message_id"] == "q4"),
        "q4 MUST NOT jump ahead of q3: {:?}",
        h.saved
    );
    hold_release.notify_one();
    let mut frames_q = Vec::new();
    let mut done_q = false;
    while let Some(f) = h.saved.pop_front() {
        record_lifecycle(&f, &mut frames_q);
        if f["event"] == "turn_finished" && f["turn"] == "q1" {
            done_q = true;
            break;
        }
    }
    if !done_q {
        time::timeout(TIMEOUT, async {
            loop {
                let f = h.read().await;
                record_lifecycle(&f, &mut frames_q);
                if f["event"] == "turn_finished" && f["turn"] == "q1" {
                    break;
                }
            }
        })
        .await
        .expect("q1 should absorb q2, q3, q4 in FIFO order and finish");
    }
    // q2 was already consumed via h.find above; step 2 MUST emit q3 then q4 with NO duplicate q2.
    assert_eq!(
        frames_q
            .iter()
            .filter(|(ev, _, _, _)| ev == "interjected")
            .cloned()
            .collect::<Vec<_>>(),
        vec![
            ("interjected".into(), "q1".into(), Some("q3".into()), None),
            ("interjected".into(), "q1".into(), Some("q4".into()), None),
        ],
        "Path 7 MUST emit q3 then q4 with zero duplicate q2"
    );
    h.wait_all_idle().await;
    {
        let batches = seen_batches.lock().unwrap();
        let step2 = batches
            .iter()
            .find(|b| b.iter().any(|m| m.contains("R6_Q2_PREFIX")))
            .expect("step 2 must absorb q2, q3, q4");
        let p2 = step2
            .iter()
            .position(|m| m.contains("R6_Q2_PREFIX"))
            .unwrap();
        let p3 = step2
            .iter()
            .position(|m| m.contains("R6_Q3_SUFFIX"))
            .unwrap();
        let p4 = step2
            .iter()
            .position(|m| m.contains("R6_Q4_AFTER_STRIP"))
            .unwrap();
        assert!(p2 < p3 && p3 < p4, "FIFO order q2 < q3 < q4: {step2:?}");
        assert!(
            !batches
                .iter()
                .flatten()
                .any(|m| m.contains("R6_T1_STRIP_MIXED")),
            "stripped T1 MUST NOT reach model"
        );
    }

    // Verify history / transcript consistency: cancelled items absent, absorbed items present.
    let history = h.result("history", Some(json!({"limit": 200}))).await;
    let items = history["items"].as_array().expect("history items array");
    for executed in [
        "R6_A2_FIRST",
        "R6_A3_AFTER_STRIP",
        "R6_S2_FIFO",
        "R6_S3_FIFO",
        "R6_M2_NORMAL_ORDER",
        "R6_M3_NORMAL_ORDER",
        "R6_Q2_PREFIX",
        "R6_Q3_SUFFIX",
        "R6_Q4_AFTER_STRIP",
    ] {
        assert!(
            items
                .iter()
                .any(|item| item["text"].as_str().is_some_and(|t| t.contains(executed))),
            "history must contain executed message {executed}"
        );
    }
    for never_executed in [
        "R6_B2_NEVER_RUN",
        "R6_B3_SINGLE_STOP",
        "R6_B4_FULL_STOP",
        "R6_N2_STOP_ALL",
        "R6_N3_STOP_ONE",
        "R6_T1_STRIP_DEMOTE",
        "R6_T1_STRIP_TG_STOP",
        "R6_T1_STRIP_DISABLE",
        "R6_T1_STRIP_MIXED",
    ] {
        assert!(
            !items.iter().any(|item| item["text"]
                .as_str()
                .is_some_and(|t| t.contains(never_executed))),
            "history MUST NOT contain cancelled/stripped message {never_executed}"
        );
    }
    for handled_id in [
        "s1", "s2", "s3", "m1", "m2", "m3", "p1", "p2", "p3", "q1", "q2", "q3", "q4",
    ] {
        assert!(
            h.server
                .app
                .topics
                .is_message_handled_in(OWNER_SPACE, DESKTOP_TAPE, handled_id)
                .await
                .unwrap(),
            "ledger must mark {handled_id} handled"
        );
    }

    h.close().await;
}

/// Round 7 narrow race fix: after a running turn hands off to another channel or turn
/// (`D1 -> T1`, `D1 -> T1 -> D2`, `T1 -> D3`), a delayed `stop({"turn": old_id})` MUST NOT abort
/// the handed-off active turn or corrupt its approval state, while genuine active-turn `stop`,
/// queued-item `stop`, Telegram `/stop`, queue rescue, and pure-Desktop #134 immediate
/// `interjected` continue working normally.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r7_stale_turn_stop_never_aborts_handed_off_turn() {
    // The receipt reaction precedes routing. Do not release a held model step
    // or cancel its turn until the incoming Telegram message has actually queued.
    async fn wait_for_telegram_queue(h: &Harness) {
        let channel = format!("telegram:{USER}");
        time::timeout(TIMEOUT, async {
            while h.server.app.hub.activity(&h.server.app, &channel)["queued"] == 0 {
                time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("expected a queued Telegram follow-up");
    }

    let temp = Temp::new();
    let updates: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
    let next_msg_id = Arc::new(AtomicI64::new(7700));
    let api = Arc::new(
        BotApi::start({
            let updates = updates.clone();
            let next_msg_id = next_msg_id.clone();
            move |call| match call.method.as_str() {
                "getUpdates" => {
                    let mut batch = Vec::new();
                    let mut q = updates.lock().unwrap();
                    while let Some(u) = q.pop_front() {
                        batch.push(u);
                    }
                    Some(BotReply::ok(json!(batch)))
                }
                "sendMessage" => Some(BotReply::ok(json!({
                    "message_id": next_msg_id.fetch_add(1, Ordering::SeqCst)
                }))),
                _ => Some(BotReply::normal(call)),
            }
        })
        .await,
    );

    let step_entered = Arc::new(Notify::new());
    let step_release = Arc::new(Notify::new());

    struct R7Model {
        step_entered: Arc<Notify>,
        step_release: Arc<Notify>,
        marker_path: std::path::PathBuf,
    }

    #[async_trait]
    impl Model for R7Model {
        async fn complete(
            &self,
            request: &LlmRequest,
            _: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let step_users: Vec<String> = request
                .messages
                .iter()
                .rev()
                .take_while(|m| !matches!(m, Message::Assistant(_)))
                .filter_map(|m| match m {
                    Message::User(t) => Some(t.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let last = step_users.last().cloned().unwrap_or_default();
            let after_tool = matches!(request.messages.last(), Some(Message::Tool(_)));

            if last.contains("R7_TOOL_HOLD") {
                let waiter = self.step_release.notified();
                tokio::pin!(waiter);
                waiter.as_mut().enable();
                self.step_entered.notify_one();
                waiter.await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![call("task_list", json!({}))],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("R7_SHELL_ASK") && !after_tool {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![ToolCall {
                            id: "call-r7-shell".into(),
                            name: "shell".into(),
                            arguments: json!({
                                "command": format!("touch {}", self.marker_path.display())
                            }),
                        }],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            if last.contains("R7_FINAL_HOLD") {
                let waiter = self.step_release.notified();
                tokio::pin!(waiter);
                waiter.as_mut().enable();
                self.step_entered.notify_one();
                waiter.await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: format!("DONE_FINAL:{last}"),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            Ok(LlmResponse {
                message: AssistantMessage {
                    content: format!("ECHO:{last}"),
                    ..Default::default()
                },
                ..Default::default()
            })
        }
    }

    let marker_path = temp.0.join("home").join("r7_never_created.marker");
    let model: Arc<dyn Model> = Arc::new(R7Model {
        step_entered: step_entered.clone(),
        step_release: step_release.clone(),
        marker_path: marker_path.clone(),
    });
    let judge = RecordingJudge::new(|_| "continue".into());
    let mut h = Harness::start_hosted(
        &temp,
        model,
        judge,
        api.clone(),
        vec![USER],
        true,
        ApprovalMode::Ask,
    )
    .await;
    h.find(|f| f["event"] == "channel" && f["state"] == "running")
        .await;

    // Seed shared OWNER_SPACE topic #1.
    h.desktop_send("r7_seed", "R7_SEED").await;
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "r7_seed")
        .await;
    h.wait_all_idle().await;

    let next_update_id = AtomicI64::new(1);
    let next_tg_msg = AtomicI64::new(9700);

    // ── Path 1: D1 -> T1 handoff + delayed Desktop stop(turn="d1") + queued D2 stop(turn="d2") ──
    h.saved.clear();
    h.desktop_send("d1", "R7_TOOL_HOLD_D1").await;
    time::timeout(TIMEOUT, step_entered.notified())
        .await
        .expect("d1 should enter step 1");
    let t1_mid = next_tg_msg.fetch_add(1, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        t1_mid,
        "R7_FINAL_HOLD_T1",
        None,
    ));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(USER) && c.body["message_id"] == json!(t1_mid)
    })
    .await;
    wait_for_telegram_queue(&h).await;
    // Release D1 step 1 -> step 2 absorbs T1 and hands off to Telegram (emits turn_finished(d1)).
    step_release.notify_one();
    let d1_fin = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d1")
        .await;
    assert_eq!(d1_fin["cancelled"], false);
    assert_eq!(d1_fin["text"], Value::Null);
    time::timeout(TIMEOUT, step_entered.notified())
        .await
        .expect("T1 should enter step 2");
    assert_eq!(h.result("state", None).await["turns"], json!([]));

    // Queue Desktop d2 behind active Telegram T1.
    h.desktop_send("d2", "R7_QUEUED_D2").await;
    assert_eq!(h.result("state", None).await["queued"], 1);

    // Delayed Desktop stop(turn="d1") MUST NOT abort T1 or cancel unrelated d2!
    let stale_stop = h.result("stop", Some(json!({"turn": "d1"}))).await;
    assert_eq!(
        stale_stop,
        json!({"stopped": []}),
        "delayed stop(turn='d1') after D1->T1 handoff MUST be a no-op"
    );
    assert_eq!(h.result("state", None).await["queued"], 1);

    // Genuine stop(turn="d2") cancels ONLY queued d2 and still leaves active T1 untouched!
    let stop_d2 = h.result("stop", Some(json!({"turn": "d2"}))).await;
    assert_eq!(stop_d2, json!({"stopped": ["d2"]}));
    let d2_fin = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d2")
        .await;
    assert_eq!(d2_fin["cancelled"], true);

    // Release T1 -> T1 MUST finish and deliver its reply to Telegram!
    step_release.notify_one();
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(USER)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("DONE_FINAL:") && t.contains("R7_FINAL_HOLD_T1"))
    })
    .await;
    h.wait_all_idle().await;

    // ── Path 2: D1 -> T1 -> D2 (back to Desktop with open approval + queued T_rescue) ──
    h.saved.clear();
    h.desktop_send("h1", "R7_TOOL_HOLD_H1").await;
    time::timeout(TIMEOUT, step_entered.notified())
        .await
        .expect("h1 enters step 1");
    let t2_mid = next_tg_msg.fetch_add(1, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        t2_mid,
        "R7_TOOL_HOLD_T2",
        None,
    ));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(USER) && c.body["message_id"] == json!(t2_mid)
    })
    .await;
    wait_for_telegram_queue(&h).await;
    step_release.notify_one();
    h.find(|f| f["event"] == "turn_finished" && f["turn"] == "h1")
        .await;
    time::timeout(TIMEOUT, step_entered.notified())
        .await
        .expect("T2 enters step 2");

    // Send Desktop h2 (opens Ask shell prompt on Desktop) while T2 is in step 2.
    h.desktop_send("h2", "R7_SHELL_ASK_H2").await;
    step_release.notify_one();
    h.find(|f| f["event"] == "turn_started" && f["turn"] == "h2")
        .await;
    let prompt_h2 = h.find(|f| f["event"] == "prompt").await;
    let prompt_id = prompt_h2["prompt_id"].as_str().unwrap().to_owned();
    assert_eq!(h.result("state", None).await["turns"], json!(["h2"]));

    // Queue Telegram T_rescue behind active Desktop h2 so we verify rescue when h2 is stopped.
    let t_rescue_mid = next_tg_msg.fetch_add(1, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        t_rescue_mid,
        "R7_RESCUED_TG",
        None,
    ));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(USER) && c.body["message_id"] == json!(t_rescue_mid)
    })
    .await;
    wait_for_telegram_queue(&h).await;

    // Delayed Desktop stop(turn="h1") MUST NOT abort h2 OR cancel h2's open Desktop approval card!
    let stale_h1 = h.result("stop", Some(json!({"turn": "h1"}))).await;
    assert_eq!(
        stale_h1,
        json!({"stopped": []}),
        "delayed stop(turn='h1') after H1->T2->H2 MUST NOT touch H2"
    );
    let open_prompts = h.result("prompts", None).await;
    assert_eq!(
        open_prompts["prompts"].as_array().map(Vec::len),
        Some(1),
        "delayed stop(turn='h1') MUST NOT close H2's open Desktop approval card: {open_prompts}"
    );
    assert_eq!(h.result("state", None).await["turns"], json!(["h2"]));

    // Genuine Desktop stop(turn="h2") MUST stop h2, close h2's approval card, never run shell,
    // AND rescue queued Telegram T_rescue!
    let stop_h2 = h.result("stop", Some(json!({"turn": "h2"}))).await;
    assert_eq!(stop_h2, json!({"stopped": ["h2"]}));
    let closed_h2 = h
        .find(|f| f["event"] == "prompt_closed" && f["prompt_id"] == prompt_id)
        .await;
    assert_eq!(closed_h2["prompt_id"], prompt_id);
    let h2_fin = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "h2")
        .await;
    assert_eq!(h2_fin["cancelled"], true);
    assert!(
        !marker_path.exists(),
        "stopped H2 shell command MUST NOT execute"
    );
    api.wait("sendMessage", |c| {
        c.body["chat_id"] == json!(USER)
            && c.body["text"]
                .as_str()
                .is_some_and(|t| t.contains("ECHO:") && t.contains("R7_RESCUED_TG"))
    })
    .await;
    h.wait_all_idle().await;

    // ── Path 3: T3 -> D3 reverse handoff + Telegram `/stop` only stops queued T4, Desktop stop(d3) stops D3 ──
    h.saved.clear();
    let t3_mid = next_tg_msg.fetch_add(1, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        t3_mid,
        "R7_TOOL_HOLD_T3",
        None,
    ));
    time::timeout(TIMEOUT, step_entered.notified())
        .await
        .expect("T3 enters step 1");
    h.desktop_send("d3", "R7_FINAL_HOLD_D3").await;
    step_release.notify_one();
    h.find(|f| f["event"] == "turn_started" && f["turn"] == "d3")
        .await;
    time::timeout(TIMEOUT, step_entered.notified())
        .await
        .expect("D3 enters step 2 after T3->D3 handoff");

    // Queue Telegram T4 behind active Desktop D3, then send Telegram `/stop`.
    let t4_mid = next_tg_msg.fetch_add(1, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        t4_mid,
        "R7_TG_QUEUED_STOP",
        None,
    ));
    api.wait("setMessageReaction", |c| {
        c.body["chat_id"] == json!(USER) && c.body["message_id"] == json!(t4_mid)
    })
    .await;
    wait_for_telegram_queue(&h).await;
    let prev_tg_sends = api.records("sendMessage").len();
    let tg_stop_mid = next_tg_msg.fetch_add(1, Ordering::SeqCst);
    updates.lock().unwrap().push_back(tg_update_msg(
        next_update_id.fetch_add(1, Ordering::SeqCst),
        USER,
        USER,
        tg_stop_mid,
        "/stop",
        None,
    ));
    time::timeout(TIMEOUT, async {
        loop {
            if api.records("sendMessage").len() > prev_tg_sends {
                break;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Telegram /stop should acknowledge cancelling queued T4");
    // Active Desktop D3 MUST still be running!
    assert_eq!(h.result("state", None).await["turns"], json!(["d3"]));

    // Genuine Desktop stop(turn="d3") stops D3 cleanly!
    let stop_d3 = h.result("stop", Some(json!({"turn": "d3"}))).await;
    assert_eq!(stop_d3, json!({"stopped": ["d3"]}));
    step_release.notify_waiters();
    let d3_fin = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "d3")
        .await;
    assert_eq!(d3_fin["cancelled"], true);
    h.wait_all_idle().await;

    // ── Path 4: Pure Desktop #134 immediate interjected + same-channel active stop(turn="p1") ──
    h.saved.clear();
    h.desktop_send("p1", "R7_FINAL_HOLD_P1").await;
    time::timeout(TIMEOUT, step_entered.notified())
        .await
        .expect("p1 enters step 1");
    h.desktop_send("p2", "R7_P2_IMMEDIATE").await;
    let p2_int = h
        .find(|f| f["event"] == "interjected" && f["turn"] == "p1" && f["message_id"] == "p2")
        .await;
    assert_eq!(p2_int["message_id"], "p2");
    assert_eq!(h.result("state", None).await["queued"], 0);
    let stop_p1 = h.result("stop", Some(json!({"turn": "p1"}))).await;
    assert_eq!(stop_p1, json!({"stopped": ["p1"]}));
    step_release.notify_waiters();
    let p1_fin = h
        .find(|f| f["event"] == "turn_finished" && f["turn"] == "p1")
        .await;
    assert_eq!(p1_fin["cancelled"], true);
    h.wait_all_idle().await;

    h.close().await;
}
