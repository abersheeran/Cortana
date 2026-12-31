use crate::prompt_surface::PromptContext;
use cortana_live::Outbox;
use std::collections::VecDeque;
use std::{
    fs::OpenOptions,
    future::pending,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crate::policy::{ApprovalMode, AutoJudge, ShellPolicy};
use async_trait::async_trait;
use cortana_claude_code::{Approver as ClaudeApprover, Choice, ClaudeCode, Question, SessionInfo};
use cortana_core::{
    AssistantMessage, Delta, EntryKind, LlmRequest, LlmResponse, Message, Model, ModelError,
    RunContext, Tape, ToolCall, ToolContext, Usage,
};
use cortana_memory::Memory;
use cortana_shell::{Shell, ShellConfig};
use cortana_skills::{Skills, SkillsConfig};
use tokio::{
    io::{BufReader, DuplexStream, Lines, ReadHalf, WriteHalf},
    sync::{Notify, oneshot},
    task::JoinHandle,
};

use super::*;
use crate::{
    app::{AppSettings, Ask, INTERJECTION_FRAME, LEGACY_INTERJECTION_FRAME},
    channels::Host,
    claude_prompts::Owners,
    test_support::{BotApi, BotReply, LarkFixture, TOKEN, Temp, USER, lark_message, no_processes},
};

#[path = "desktop_approval_tests.rs"]
mod approvals;

enum Step {
    Calls(Vec<ToolCall>),
    Reply(&'static str),
    RetriedReply(&'static str),
    Wait(Arc<Notify>, Vec<ToolCall>),
    Stream(Arc<Notify>, &'static str),
    Fail,
    ModelFailure(ModelError),
}

#[derive(Default)]
struct Script {
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<LlmRequest>>,
}

impl Script {
    fn new(steps: impl IntoIterator<Item = Step>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into_iter().collect()),
            ..Default::default()
        })
    }
}

#[async_trait]
impl Model for Script {
    async fn complete(
        &self,
        request: &LlmRequest,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        self.requests.lock().unwrap().push(request.clone());
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected model step");
        let mut message = AssistantMessage::default();
        let mut usage = Usage::default();
        match step {
            Step::Calls(calls) => message.tool_calls = calls,
            Step::Reply(text) => {
                on_delta(Delta::Text(text.into()));
                message.content = text.into();
            }
            Step::RetriedReply(text) => {
                on_delta(Delta::Reasoning("Partial reasoning".into()));
                on_delta(Delta::Text("Partial reply".into()));
                on_delta(Delta::Reset);
                on_delta(Delta::Reasoning("Recovered reasoning".into()));
                on_delta(Delta::Text(text.into()));
                message.content = text.into();
                message.provider_data = Some(json!({"reasoning_content":"Recovered reasoning"}));
            }
            Step::Stream(release, text) => {
                on_delta(Delta::Text(text.into()));
                release.notified().await;
                message.content = text.into();
            }
            Step::Wait(release, calls) => {
                on_delta(Delta::Reasoning("checking".into()));
                release.notified().await;
                message.provider_data = Some(json!({"reasoning_content":"checking"}));
                if !calls.is_empty() {
                    message.content = "Checking the saved records".into();
                    on_delta(Delta::Text(message.content.clone()));
                }
                message.tool_calls = calls;
                usage = Usage {
                    input_tokens: 50,
                    output_tokens: 6,
                };
            }
            Step::Fail => return Err("offline model failure".into()),
            Step::ModelFailure(error) => return Err(error.into()),
        }
        Ok(LlmResponse { message, usage })
    }
}

#[derive(Default)]
struct ContinueTopic {
    requests: Mutex<Vec<LlmRequest>>,
}

#[async_trait]
impl Model for ContinueTopic {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let answer = if request.system.starts_with("Give this topic a title") {
            "Internal title"
        } else {
            self.requests.lock().unwrap().push(request.clone());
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
            match input {
                "Check the saved invoice total" => "2",
                "Send an update with the judge offline" => {
                    return Err("offline judge failure".into());
                }
                "Send an update with an invalid judgment" => "invalid choice",
                "fourth prompt" | "cancel before start" | "Schedule a check" => "new",
                text if text.starts_with("subject ") => "new",
                _ if request.system.contains("numbered candidate") => "1",
                _ => "continue",
            }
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

struct Gui {
    stdin: WriteHalf<DuplexStream>,
    stdout: Lines<BufReader<ReadHalf<DuplexStream>>>,
    server: Arc<Server>,
    judge: Arc<ContinueTopic>,
    running: JoinHandle<Result<(), BoxError>>,
    next_id: u64,
    saved: VecDeque<Value>,
}

impl Gui {
    async fn start(temp: &Temp, model: Arc<dyn Model>, shell: bool) -> (Self, Value) {
        Self::start_with(temp, model, shell, no_processes, pending()).await
    }

    async fn start_with(
        temp: &Temp,
        model: Arc<dyn Model>,
        shell: bool,
        processes: fn() -> io::Result<String>,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> (Self, Value) {
        Self::start_with_shell(temp, model, shell.then_some(None), processes, shutdown).await
    }

    async fn start_auto(temp: &Temp, model: Arc<dyn Model>) -> (Self, Value) {
        let fast = Script::new((0..16).map(|_| Step::Reply("ask")));
        let review = Script::new(
            (0..16).map(|_| Step::Reply(r#"{"decision":"ask","reason":"Confirm the target."}"#)),
        );
        let shell = Some(AutoJudge::TwoStage { fast, review });
        Self::start_with_shell(temp, model, Some(shell), no_processes, pending()).await
    }

    async fn start_with_shell(
        temp: &Temp,
        model: Arc<dyn Model>,
        shell: Option<Option<AutoJudge>>,
        processes: fn() -> io::Result<String>,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> (Self, Value) {
        let (desktop, frames) = Desktop::channel();
        let owner = Arc::new(Owners::new(Some(desktop.clone()), None));
        let home = temp.0.join("home");
        fs::create_dir_all(&home).unwrap();
        let shell_status = shell
            .as_ref()
            .map(|judge| if judge.is_some() { "auto" } else { "ask" });
        let shell = shell.map(|judge| {
            let policy = ShellPolicy {
                local: crate::test_support::local_policy(&home),
                mode: if judge.is_some() {
                    ApprovalMode::Auto
                } else {
                    ApprovalMode::Ask
                },
                rules: Default::default(),
                judge,
                rg_configured: false,
            };
            Shell::new(
                ShellConfig {
                    env: [("HOME".into(), home.display().to_string())].into(),
                    home,
                    timeout: Duration::from_secs(60),
                },
                Arc::new(crate::shell_prompts::ShellAuthorizer {
                    owners: owner.clone(),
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
        let mut status = status(&config_path, &config).unwrap();
        if let Some(mode) = shell_status {
            status["features"]["shell"] = json!(mode);
        }
        let dsh = config.dsh.map(|settings| {
            owner.set_dsh_policy(crate::policy::ClaudeCodePolicy {
                local: config.local_policy.clone(),
                shell_rules: Default::default(),
                shell_mode: ApprovalMode::Auto,
                approval: config.dsh_approval,
                judge: None,
            });
            cortana_codex::SessionAgent::deepseek_harness(settings, owner.clone()).unwrap()
        });
        let codex = config.codex.map(|settings| {
            owner.set_codex_policy(crate::policy::ClaudeCodePolicy {
                local: config.local_policy.clone(),
                shell_rules: Default::default(),
                shell_mode: ApprovalMode::Auto,
                approval: config.codex_approval,
                judge: None,
            });
            cortana_codex::Codex::new(settings, owner.clone()).unwrap()
        });
        let claude_code = config
            .claude_code
            .map(|settings| ClaudeCode::open(settings, owner.clone()).unwrap());
        let files = config.files.map(|settings| {
            cortana_files::Files::new(
                settings,
                Arc::new(crate::file_prompts::FileAuthorizer {
                    owners: owner.clone(),
                    policy: config.local_policy.clone(),
                }),
            )
        });
        let mcp = config
            .mcp
            .map(|settings| Mcp::open(settings, owner.clone()).unwrap());
        let skills = Skills::open(
            SkillsConfig {
                dir: temp.0.join("skills"),
                records: temp.0.join("skills.json"),
                git: "git".into(),
            },
            model.clone(),
        )
        .unwrap();
        let judge = Arc::new(ContinueTopic::default());
        let app = Arc::new(
            App::new(
                model.clone(),
                judge.clone(),
                store.clone(),
                Memory::open(temp.0.join("memory")).unwrap(),
                AppSettings {
                    data_dir: config.data_dir.clone(),
                    context_tokens: 64_000,
                    compact_model: model,
                    compact_timeout: config.compact.timeout,
                    max_steps: None,
                    persona: "Test persona".into(),
                    live: config.live,
                    claude_code,
                    shell_approval: None,
                    configured_default: config.configured_default,
                    claude_code_approval: Some(config.claude_code_approval),
                    codex_approval: codex.as_ref().map(|_| config.codex_approval),
                    dsh_approval: dsh.as_ref().map(|_| config.dsh_approval),
                    dsh,
                    codex,
                    layerfs: None,
                    file_delivery: config
                        .lark
                        .as_ref()
                        .map(|_| (owner.clone(), config.local_policy.clone())),
                    files,
                    shell,
                    mcp: mcp.clone(),
                    skills,
                    home: Some(temp.0.clone()),
                    ask: Some(owner.clone()),
                },
            )
            .unwrap(),
        );
        app.lark.configure(config.lark.clone());
        owner.bind_app(&app);
        let channels = Channels::new(
            app.clone(),
            owner.clone(),
            Host::Desktop,
            config.data_dir,
            config_path,
            config.telegram,
        )
        .with_processes(processes);
        let server = Arc::new(Server {
            desktop,
            app,
            store,
            status,
            mcp,
            mcp_configured: config.mcp_configured,
            outbox: Arc::new(RouterOutbox(owner)),
            channels,
        });
        let (client, backend) = io::duplex(32 * 1024);
        let (input, output) = io::split(backend);
        let (stdout, stdin) = io::split(client);
        let running = tokio::spawn(server.clone().serve(
            BufReader::new(input),
            output,
            frames,
            shutdown,
        ));
        let mut gui = Self {
            stdin,
            stdout: BufReader::new(stdout).lines(),
            server,
            judge,
            running,
            next_id: 1,
            saved: VecDeque::new(),
        };
        let ready = gui.next().await;
        assert_eq!(ready["event"], "ready");
        (gui, ready)
    }

    async fn next(&mut self) -> Value {
        let line = time::timeout(Duration::from_secs(5), self.stdout.next_line())
            .await
            .expect("desktop server stopped responding")
            .unwrap()
            .expect("desktop stdout closed");
        serde_json::from_str(&line).unwrap()
    }

    async fn find(&mut self, matches: impl Fn(&Value) -> bool) -> Value {
        if let Some(index) = self.saved.iter().position(&matches) {
            return self.saved.remove(index).unwrap();
        }
        loop {
            let frame = self.next().await;
            if matches(&frame) {
                return frame;
            }
            self.saved.push_back(frame);
        }
    }

    async fn event(&mut self, name: &str) -> Value {
        self.find(|frame| frame["event"] == name).await
    }

    async fn write(&mut self, method: &str, params: Option<Value>) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let mut frame = json!({"id": id, "method": method});
        if let Some(params) = params {
            frame["params"] = params;
        }
        write_line(&mut self.stdin, &frame).await.unwrap();
        id
    }

    async fn response(&mut self, id: u64) -> Value {
        self.find(|frame| frame.get("event").is_none() && frame["id"] == id)
            .await
    }

    async fn request(&mut self, method: &str, params: Option<Value>) -> Value {
        let id = self.write(method, params).await;
        self.response(id).await
    }

    async fn result(&mut self, method: &str, params: Option<Value>) -> Value {
        let response = self.request(method, params).await;
        response
            .get("result")
            .unwrap_or_else(|| panic!("request {method}: {response}"))
            .clone()
    }

    async fn send(&mut self, id: &str, text: &str) {
        assert_eq!(
            self.result("send", Some(json!({"message_id": id, "text": text})))
                .await,
            json!({})
        );
    }

    async fn close(mut self) {
        self.stdin.shutdown().await.unwrap();
        time::timeout(Duration::from_secs(5), &mut self.running)
            .await
            .expect("server did not stop on EOF")
            .unwrap()
            .unwrap();
    }
}

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: format!("call-{name}"),
        name: name.into(),
        arguments,
    }
}

fn shell_call(command: &str) -> Step {
    Step::Calls(vec![call("shell", json!({"command": command}))])
}

fn pending_document(temp: &Temp) -> Value {
    let path = temp.0.join(crate::pending_work::FILE_NAME);
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[tokio::test]
async fn desktop_eof_checkpoints_databases_and_preserves_a_continuation_across_two_restarts() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;

    let temp = Temp::new();
    let archive_dir = temp.0.join("lark");
    let archive = cortana_channel_lark::LarkArchive::open(&archive_dir)
        .await
        .unwrap();
    archive.commit_dreamed_through(1).await.unwrap();
    let archive_wal = archive_dir.join("archive.db-wal");
    let transcripts_wal = temp.0.join("transcripts.db-wal");
    let pending_path = temp.0.join(crate::pending_work::FILE_NAME);
    assert!(fs::metadata(&archive_wal).unwrap().len() > 0);

    for restarting in [false, true] {
        let model = Script::new([Step::Wait(Arc::default(), vec![])]);
        let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
        if !restarting {
            gui.send("original", "Check the saved question").await;
        }
        let started = gui.event("turn_started").await;
        assert_eq!(gui.event("reasoning").await["turn"], started["turn"]);
        assert_eq!(
            model.requests.lock().unwrap()[0].messages,
            [Message::User("Check the saved question".into())]
        );
        let store = gui.server.store.clone();
        assert!(fs::metadata(&transcripts_wal).unwrap().len() > 0 || restarting);
        gui.close().await;
        assert_eq!(fs::metadata(&transcripts_wal).unwrap().len(), 0);
        assert_eq!(fs::metadata(&archive_wal).unwrap().len(), 0);
        let pending = pending_document(&temp);
        assert_eq!(pending["version"], 1);
        assert_eq!(pending["items"].as_array().unwrap().len(), 1);
        let saved = &pending["items"][0];
        assert_eq!(saved["channel"], DESKTOP_TAPE);
        assert_eq!(
            saved["kind"],
            json!({"type":"continue", "interrupted_tool":false})
        );
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&pending_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let entries = store.read(DESKTOP_TAPE).await.unwrap();
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(entry.kind, EntryKind::Message(Message::User(_))))
                .count(),
            1
        );
    }

    let model = Script::new([Step::Reply("Recovered answer")]);
    let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
    let started = gui.event("turn_started").await;
    let finished = gui.event("turn_finished").await;
    assert_eq!(finished["turn"], started["turn"]);
    assert_eq!(finished["text"], "Recovered answer");
    assert_eq!(
        model.requests.lock().unwrap()[0].messages,
        [Message::User("Check the saved question".into())]
    );
    let history = gui.result("history", None).await;
    let items = history["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["text"], "Check the saved question");
    assert_eq!(items[1]["text"], "Recovered answer");
    assert!(!pending_path.exists());
    gui.close().await;
    drop(archive);
}

#[tokio::test]
async fn desktop_resumes_an_interrupted_tool_with_a_hidden_restart_note() {
    let temp = Temp::new();
    let model = Script::new([shell_call("printf recover")]);
    let (mut gui, _) = Gui::start(&temp, model, true).await;
    gui.send("tool", "Check the local result").await;
    gui.event("prompt").await;
    gui.close().await;
    assert_eq!(
        pending_document(&temp)["items"][0]["kind"],
        json!({"type":"continue", "interrupted_tool":true})
    );

    let model = Script::new([Step::Reply("Checked and continued")]);
    let (mut gui, _) = Gui::start(&temp, model.clone(), true).await;
    let started = gui.event("turn_started").await;
    let finished = gui.event("turn_finished").await;
    assert_eq!(finished["turn"], started["turn"]);
    assert_eq!(finished["text"], "Checked and continued");
    {
        let requests = model.requests.lock().unwrap();
        assert!(matches!(
            requests[0].messages.as_slice(),
            [Message::User(_), Message::Assistant(_), Message::Tool(tool), Message::User(note)]
                if tool.is_error && note.contains("Verify any side effects before repeating it")
        ));
    }
    let entries = gui.server.store.read(DESKTOP_TAPE).await.unwrap();
    assert!(entries.iter().any(
        |entry| matches!(entry.kind, EntryKind::Message(Message::User(_)))
            && entry.meta["source"] == "resume"
            && entry.meta["channel"] == DESKTOP_TAPE
    ));
    let history = gui.result("history", None).await;
    let items = history["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["text"], "Check the local result");
    assert_eq!(items[1]["text"], "Checked and continued");
    gui.close().await;
}

#[tokio::test]
async fn desktop_restart_replays_pending_interjections_and_inbox_in_order() {
    let temp = Temp::new();
    let model = Script::new([Step::Wait(Arc::default(), vec![])]);
    let (mut gui, _) = Gui::start(&temp, model, false).await;
    gui.send("original", "Start the check").await;
    gui.event("reasoning").await;
    let original = gui.event("message_saved").await["history_id"]
        .as_u64()
        .unwrap();
    gui.send("first", "Check the first report").await;
    gui.send("command", "/mcp").await;
    let attachment = temp.0.join("second-report.txt");
    fs::write(&attachment, "Example report").unwrap();
    gui.result(
        "send",
        Some(json!({
            "message_id": "second",
            "text": "Check the second report",
            "reply_to": original,
            "attachments": [{"path": attachment}],
        })),
    )
    .await;
    gui.close().await;

    let pending = pending_document(&temp);
    let items = pending["items"].as_array().unwrap();
    assert_eq!(items.len(), 3);
    assert_eq!(items[0]["kind"]["type"], "continue");
    assert_eq!(items[1]["kind"]["type"], "queued");
    assert_eq!(items[1]["kind"]["text"], "Check the first report");
    assert_eq!(items[2]["kind"]["type"], "queued");
    assert_eq!(items[2]["kind"]["caption"], "Check the second report");
    assert_eq!(items[2]["reply_to"]["message_id"], original);
    assert_eq!(
        items[2]["kind"]["attachments"][0]["name"],
        "second-report.txt"
    );

    let model = Script::new(
        [
            "Check complete",
            "First report checked",
            "Second report checked",
        ]
        .map(Step::Reply),
    );
    let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
    for reply in [
        "Check complete",
        "First report checked",
        "Second report checked",
    ] {
        assert_eq!(gui.event("turn_finished").await["text"], reply);
    }
    let history = gui.result("history", None).await;
    let owners: Vec<_> = history["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["role"] == "owner")
        .map(|item| item["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        owners,
        [
            "Start the check",
            "Check the first report",
            "Check the second report"
        ]
    );
    assert_eq!(model.requests.lock().unwrap().len(), 3);
    assert!(history["items"].as_array().unwrap().iter().any(|item| {
        item["text"] == "Check the second report"
            && item["attachments"][0]["name"] == "second-report.txt"
            && item["reply_to"]["id"] == original
    }));
    assert!(model.requests.lock().unwrap()[2].messages.iter().any(|message|
        matches!(message, Message::User(text) if text.contains("> Start the check") && text.contains("Check the second report"))));
    gui.close().await;
}

#[tokio::test]
async fn desktop_explicit_stop_is_not_saved_for_restart() {
    let temp = Temp::new();
    let model = Script::new([Step::Wait(Arc::default(), vec![])]);
    let (mut gui, _) = Gui::start(&temp, model, false).await;
    gui.send("stopped", "Stop this check").await;
    gui.event("reasoning").await;
    gui.send("queued", "Stop this follow-up too").await;
    gui.result("stop", Some(json!({}))).await;
    assert_eq!(gui.event("turn_finished").await["cancelled"], true);
    gui.close().await;
    assert!(!temp.0.join(crate::pending_work::FILE_NAME).exists());

    let model = Script::new([]);
    let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
    let state = gui.result("state", None).await;
    assert_eq!(state["turns"], json!([]));
    assert_eq!(state["queued"], 0);
    assert!(model.requests.lock().unwrap().is_empty());
    gui.close().await;
}

#[tokio::test]
async fn telegram_pending_work_is_claimed_only_for_currently_authorized_chats() {
    use cortana_channel_telegram::{Client, TelegramConfig};

    let temp = Temp::new();
    let revoked = USER + 1;
    let model = Script::new((0..2).map(|_| Step::Wait(Arc::default(), vec![])));
    let (gui, _) = Gui::start(&temp, model.clone(), false).await;
    let app = &gui.server.app;
    let mut config = TelegramConfig::new(TOKEN, [USER, revoked].into());
    config.api_base = "http://127.0.0.1:1".into();
    let client = Client::new(&config).unwrap();
    for (user, text) in [(USER, "Authorized question"), (revoked, "Revoked question")] {
        let name = format!("telegram:{user}");
        app.hub.attach(
            &name,
            crate::hub::Surface::telegram(client.chat(user), true),
        );
        app.hub
            .submit(
                app,
                &name,
                Submission::new("fixture".into(), text.into(), RouteHint::Auto),
            )
            .await
            .unwrap();
    }
    time::timeout(Duration::from_secs(2), async {
        while model.requests.lock().unwrap().len() != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    time::pause();
    let started = time::Instant::now();
    {
        let drain = app
            .hub
            .drain_prefix(app, "telegram:", Duration::from_secs(10), true);
        tokio::pin!(drain);
        tokio::select! {
            _ = &mut drain => panic!("Telegram stopped before its grace period elapsed"),
            () = time::sleep(Duration::from_secs(9)) => (),
        }
        assert!(!temp.0.join(crate::pending_work::FILE_NAME).exists());
        drain.await.unwrap();
    }
    assert!(started.elapsed() >= Duration::from_secs(10));
    time::resume();
    let pending = pending_document(&temp);
    assert_eq!(pending["items"].as_array().unwrap().len(), 2);
    gui.close().await;

    let model = Script::new([Step::Reply("")]);
    let (gui, _) = Gui::start(&temp, model.clone(), false).await;
    // A disabled host does not claim Telegram work.
    assert_eq!(pending_document(&temp), pending);
    let app = &gui.server.app;
    config.allowed_users = [USER].into();
    let client = Client::new(&config).unwrap();
    app.hub.resume_telegram(app, &client).await.unwrap();
    let authorized = format!("telegram:{USER}");
    time::timeout(Duration::from_secs(2), app.hub.wait_idle(&authorized))
        .await
        .unwrap();
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(
        model.requests.lock().unwrap()[0].messages,
        [Message::User("Authorized question".into())]
    );
    assert!(!temp.0.join(crate::pending_work::FILE_NAME).exists());
    gui.close().await;
}

#[test]
fn advertises_only_direct_peekaboo_launches_for_permission_checks() {
    let temp = Temp::new();
    let path = temp.0.join("config.toml");
    for (command, args, extra, supported) in [
        ("/opt/homebrew/bin/peekaboo", "mcp", "", true),
        ("/usr/local/bin/peekaboo", "mcp", "", true),
        ("/tmp/peekaboo", "mcp", "", false),
        (
            "/opt/homebrew/bin/peekaboo",
            "mcp",
            "enabled = false",
            false,
        ),
        (
            "/opt/homebrew/bin/peekaboo",
            "mcp",
            "env.KEY = 'secret'",
            false,
        ),
        ("/opt/homebrew/bin/peekaboo", "other", "", false),
    ] {
        let config = Config::parse(
            &format!("[model]\nname = 'offline'\n[mcp.servers.my_mac]\ncommand = '{command}'\nargs = ['{args}']\n{extra}"),
            &temp.0,
            false,
        ).unwrap();
        let status = status(&path, &config).unwrap();
        assert_eq!(
            status["features"].get("peekaboo").cloned(),
            supported.then(|| json!({"server": "my_mac", "command": command}))
        );
    }
}

#[test]
fn reports_configured_file_approval_modes_and_disablement() {
    let temp = Temp::new();
    let path = temp.0.join("config.toml");
    for (settings, expected) in [
        ("approval = \"auto\"", json!("auto")),
        ("approval = \"ask\"", json!("ask")),
        ("approval = \"allow\"", json!("allow")),
        ("enabled = false", Value::Null),
    ] {
        let config = Config::parse(
            &format!("[model]\nname = \"offline\"\n[files]\n{settings}"),
            &temp.0,
            false,
        )
        .unwrap();
        assert_eq!(
            status(&path, &config).unwrap()["features"]["files"],
            expected
        );
    }
}

#[tokio::test]
async fn desktop_directs_mac_permission_failures_to_the_system_permissions_guide() {
    let temp = Temp::new();
    fs::write(
        temp.0.join("config.toml"),
        "[model]\nname = 'offline'\n[mcp.servers.mac]\ncommand = 'unused-test-command'\n",
    )
    .unwrap();
    let model = Script::new([Step::Reply("Done")]);
    let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
    gui.send("check", "Check the desktop").await;
    gui.event("turn_finished").await;
    assert!(
        model.requests.lock().unwrap()[0]
            .system
            .contains("Cortana → 设置 → 系统权限")
    );
    gui.close().await;
}

#[tokio::test]
async fn ask_mode_file_write_uses_the_originating_desktop_prompt_and_waits_to_create_the_file() {
    let temp = Temp::new();
    fs::write(
        temp.0.join("config.toml"),
        "[model]\nname = \"scripted\"\n[sleep]\nidle_minutes = 0\n[files]\napproval = \"ask\"\n",
    )
    .unwrap();
    let path = temp.0.join("new-parent/file.txt");
    let script = Script::new([
        Step::Calls(vec![call(
            "file_write",
            json!({"path": path, "content": "<draft>"}),
        )]),
        Step::Reply("Written"),
    ]);
    let (mut gui, ready) = Gui::start(&temp, script, false).await;
    assert_eq!(ready["features"]["files"], "ask");
    gui.send("write", "Write a note").await;
    let prompt = gui.event("prompt").await;
    assert_eq!(prompt["source"], json!({"turn":"write"}));
    let html = prompt["html"].as_str().unwrap();
    assert!(html.contains("<b>文件写入请求</b>"));
    assert!(html.contains(&format!("路径：{}", path.display())));
    assert!(html.contains("<pre>&lt;draft&gt;</pre>"));
    assert_eq!(
        prompt["buttons"],
        json!([[{"label":"允许","data":"allow"},{"label":"暂时允许","data":"session"},{"label":"拒绝","data":"deny"}]])
    );
    assert!(!prompt["html"].as_str().unwrap().contains("话题"));
    assert!(!path.parent().unwrap().exists());
    gui.result(
        "answer",
        Some(json!({"prompt_id": prompt["prompt_id"], "button":"allow"})),
    )
    .await;
    assert_eq!(gui.event("tool_finished").await["is_error"], false);
    assert_eq!(gui.event("turn_finished").await["text"], "Written");
    assert_eq!(fs::read_to_string(path).unwrap(), "<draft>");
    gui.close().await;
}

#[tokio::test]
async fn desktop_reports_both_coding_agents_and_registers_their_tools() {
    let temp = Temp::new();
    fs::write(
        temp.0.join("config.toml"),
        "[model]\nname='scripted'\n[sleep]\nidle_minutes=0\n[claude_code]\n[codex]\n[dsh]\n",
    )
    .unwrap();
    let script = Script::new([Step::Reply("ready")]);
    let (mut gui, ready) = Gui::start(&temp, script.clone(), false).await;
    assert_eq!(ready["features"]["claude_code"], true);
    assert_eq!(ready["features"]["codex"], true);
    assert_eq!(ready["features"]["dsh"], true);
    assert_eq!(
        gui.result("status", None).await["features"],
        ready["features"]
    );
    gui.send("check", "Check tools").await;
    assert_eq!(gui.event("turn_finished").await["text"], "ready");
    gui.close().await;

    let requests = script.requests.lock().unwrap();
    for name in [
        "claude_code",
        "claude_code_sessions",
        "codex",
        "codex_sessions",
        "dsh",
        "dsh_sessions",
    ] {
        assert!(
            requests[0].tools.iter().any(|tool| tool.name == name),
            "{name}"
        );
    }
}

#[tokio::test]
async fn ready_status_and_request_validation() {
    let temp = Temp::new();
    let (mut gui, mut ready) = Gui::start(&temp, Script::new([]), false).await;
    assert_eq!(ready["protocol"], 4);
    assert_eq!(ready["channels"][0]["name"], "desktop");
    assert_eq!(ready["channels"][1]["state"], "disabled");
    assert_eq!(ready["model"], "scripted");
    assert_eq!(ready["tape"], "desktop");
    assert_eq!(ready["timezone"], "+08:00");
    assert_eq!(ready["features"]["code_agent"]["layerfs"]["enabled"], false);
    assert!(ready["features"]["code_agent"]["layerfs"]["available"].is_boolean());
    assert!(ready["features"]["code_agent"]["layerfs"]["platform_supported"].is_boolean());
    let mut features = ready["features"].clone();
    features["code_agent"]
        .as_object_mut()
        .unwrap()
        .remove("layerfs");
    assert_eq!(
        features,
        json!({
            "bypass": false,
            "claude_code": false, "codex": false, "dsh": false, "files": "auto", "shell": null,
            "code_agent":{"configured_default":null, "default":null, "agents":[
                {"id":"claude_code","label":"Claude Code","enabled":false,"approval":null},
                {"id":"codex","label":"Codex","enabled":false,"approval":null},
                {"id":"dsh","label":"DeepSeek Harness","enabled":false,"approval":null}
            ]},
            "mcp": false, "sleep_idle_minutes": 0, "reply_to": true,
        })
    );
    ready.as_object_mut().unwrap().remove("event");
    assert_eq!(gui.result("status", None).await, ready);
    assert_eq!(
        gui.result("state", None).await,
        json!({
            "busy": false, "queued": 0, "turns": [], "sleeping": false, "tasks_running": 0,
        })
    );
    assert_eq!(gui.result("stop", None).await, json!({"stopped": []}));
    assert_eq!(
        gui.result("claude_sessions", None).await,
        json!({"enabled": false, "sessions": []})
    );
    assert_eq!(
        gui.result("mcp_status", None).await,
        json!({"enabled": false})
    );
    assert_eq!(
        gui.result("mcp_prompts", None).await,
        json!({"prompts": []})
    );
    assert_eq!(
        gui.request("foo", None).await["error"],
        "Unknown method: foo"
    );
    for removed in ["topics", "retopic"] {
        assert_eq!(
            gui.request(removed, None).await["error"],
            format!("Unknown method: {removed}")
        );
    }
    for (method, params) in [
        ("send", json!({"message_id":"m", "text":" \t"})),
        ("send", json!({"message_id":"m", "text":1})),
        ("send", json!(["m", "text"])),
        (
            "send",
            json!({"message_id":"m", "text":"hello", "topic":"new"}),
        ),
        ("stop", json!({"topic":1})),
        ("history", json!({"topic":1})),
        ("mcp_status", json!({"topic":1})),
        ("history", json!({"limit": 201})),
        ("history", json!({"before": 0})),
        ("status", json!({"extra": true})),
        ("task_cancel", json!({"id": 0})),
        ("mcp_revoke", json!({"key":"local__example", "all":true})),
        (
            "answer",
            json!({"prompt_id":"p-1", "text":"both", "button":"allow"}),
        ),
    ] {
        let response = gui.request(method, Some(params)).await;
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .starts_with("Invalid params"),
            "{response}"
        );
    }
    gui.stdin
        .write_all(b"not json\n{\"method\":\"status\"}\n")
        .await
        .unwrap();
    let id = gui.next_id;
    gui.next_id += 1;
    write_line(&mut gui.stdin, &json!({"id": id, "method": 0}))
        .await
        .unwrap();
    assert_eq!(
        gui.response(id).await["error"],
        "Invalid request: method must be a string"
    );
    gui.close().await;
}

#[tokio::test]
async fn desktop_reply_routes_exact_history_id_and_replays_a_relation_not_quote_text() {
    let temp = Temp::new();
    let model = Script::new([
        Step::Reply("相同回复"),
        Step::Reply("相同回复"),
        Step::Reply("继续第一件事"),
    ]);
    let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
    for id in ["first", "other"] {
        gui.send(id, &format!("subject {id}")).await;
        gui.event("turn_finished").await;
    }
    let history = gui.result("history", None).await;
    let entries = history["items"].as_array().unwrap();
    assert_eq!(entries.len(), 4);
    let owner = entries[0]["id"].as_u64().unwrap();
    let first = entries[1]["id"].as_u64().unwrap();
    assert_eq!(entries[3]["text"], entries[1]["text"]);
    for (role, seq) in [("owner", owner), ("cortana", first)] {
        let frame = gui
            .find(|frame| {
                frame["event"] == "message_saved"
                    && frame["role"] == role
                    && frame["message_id"] == "first"
            })
            .await;
        assert_eq!(frame["history_id"], seq);
    }
    let before = gui.judge.requests.lock().unwrap().len();
    let send = json!({"message_id":"follow-up", "text":"就这条", "reply_to":first});
    gui.result("send", Some(send.clone())).await;
    assert_eq!(gui.event("turn_finished").await["text"], "继续第一件事");
    assert_eq!(gui.judge.requests.lock().unwrap().len(), before);
    {
        let reqs = model.requests.lock().unwrap();
        let messages = &reqs[2].messages;
        assert!(matches!(&messages[0], Message::User(text) if text == "subject first"));
        assert!(
            matches!(&messages[1], Message::Assistant(msg) if msg.content == format!("[desktop_msg_id: {first}]\n相同回复"))
        );
        assert!(matches!(messages.last().unwrap(), Message::User(text)
            if text.contains(&format!("Reply to Cortana's message [desktop_msg_id: {first}]"))
                && text.contains("> 相同回复") && text.ends_with("\n\n就这条")));
    }
    gui.result("send", Some(send)).await;
    gui.close().await;

    let again = Script::new([Step::Reply("已找到第一条提问")]);
    let (mut gui, _) = Gui::start(&temp, again.clone(), false).await;
    let page = gui.result("history", Some(json!({"limit":2}))).await;
    let message = &page["items"][0];
    assert_eq!(message["text"], "就这条");
    assert_eq!(
        message["reply_to"],
        json!({"id":first,"role":"cortana","text":"相同回复"})
    );
    assert!(message.get("entry_id").is_none());
    assert!(page["items"][1].get("reply_to").is_none());
    gui.result(
        "send",
        Some(json!({"message_id":"back","text":"最初的提问", "reply_to":owner})),
    )
    .await;
    gui.event("turn_finished").await;
    {
        let requests = again.requests.lock().unwrap();
        let messages = &requests[0].messages;
        assert!(
            matches!(&messages[0], Message::User(text) if text == &format!("[desktop_msg_id: {owner}]\nsubject first"))
        );
        assert!(matches!(messages.last().unwrap(), Message::User(text)
            if text.contains("an earlier user message") && text.contains("> subject first")));
    }
    gui.close().await;
}

#[tokio::test]
async fn desktop_reply_rejects_hidden_unknown_and_forged_targets_before_submission() {
    let temp = Temp::new();
    let model = Script::new([Step::Reply("visible")]);
    let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
    gui.send("first", "start").await;
    gui.event("turn_finished").await;
    let history = gui.result("history", None).await;
    let visible = history["items"][1]["id"].as_u64().unwrap();
    let tape = gui.server.app.agent.tape(DESKTOP_TAPE);
    for (name, entry) in [
        (
            DESKTOP_TAPE,
            tape.event("hidden", json!("hidden")).await.unwrap(),
        ),
        (
            DESKTOP_TAPE,
            tape.append(
                EntryKind::Message(Message::User("hidden".into())),
                json!({"channel":"telegram:7"}),
            )
            .await
            .unwrap(),
        ),
        (
            "cli",
            gui.server
                .app
                .agent
                .tape("cli")
                .append(
                    EntryKind::Message(Message::User("hidden".into())),
                    Value::Null,
                )
                .await
                .unwrap(),
        ),
    ] {
        let seq = gui
            .server
            .store
            .entry_sequence(name, entry.id)
            .await
            .unwrap()
            .unwrap();
        let response = gui
            .request(
                "send",
                Some(json!({"message_id":"invalid","text":"test","reply_to":seq})),
            )
            .await;
        assert!(response["error"].as_str().unwrap().contains("原消息"));
    }
    for invalid in [
        json!(0),
        json!(-1),
        json!(999999),
        json!({"id":visible,"text":"forged"}),
    ] {
        let response = gui
            .request(
                "send",
                Some(json!({"message_id":"invalid","text":"test","reply_to":invalid})),
            )
            .await;
        assert!(response.get("error").is_some());
    }
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(gui.result("history", None).await, history);
    gui.close().await;
}

#[tokio::test]
async fn desktop_reply_uses_the_specific_delivered_task_occurrence() {
    let temp = Temp::new();
    let model = Script::new([Step::Reply("开始检查"), Step::Reply("已确认所选结果")]);
    let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
    gui.send("start", "每天检查备份").await;
    gui.event("turn_finished").await;
    let tape = gui.server.app.agent.tape(DESKTOP_TAPE);
    let task = gui.server.app.agent.tape(cortana_live::task_tape(91));
    let mut ids = Vec::new();
    for channel in [DESKTOP_TAPE, DESKTOP_TAPE, "telegram:1"] {
        let text = "[Task #91] 已备份";
        let reply = task.event("task_reply", json!(text)).await.unwrap();
        let entry = tape.append(
            EntryKind::Message(Message::Assistant(AssistantMessage {content:text.into(), ..Default::default()})),
            json!({"channel":DESKTOP_TAPE,"source":"task","task_id":91,"task_reply_id":reply.id}),
        ).await.unwrap();
        task.append(
            EntryKind::Event {
                name: "task_delivered".into(),
                data: Value::Null,
            },
            json!({"channel":channel, "task_reply_id":reply.id}),
        )
        .await
        .unwrap();
        ids.push(
            gui.server
                .store
                .entry_sequence(DESKTOP_TAPE, entry.id)
                .await
                .unwrap()
                .unwrap(),
        );
    }
    let hidden = gui
        .request(
            "send",
            Some(json!({"message_id":"hidden","text":"不可见","reply_to":ids[2]})),
        )
        .await;
    assert!(hidden.get("error").is_some());
    gui.result(
        "send",
        Some(json!({"message_id":"visible","text":"请看这次","reply_to":ids[1]})),
    )
    .await;
    gui.event("turn_finished").await;
    let history = gui.result("history", None).await;
    let items = history["items"].as_array().unwrap();
    assert_eq!(items[4]["reply_to"]["id"], ids[1]);
    {
        let requests = model.requests.lock().unwrap();
        let messages = &requests[1].messages;
        assert!(
            matches!(&messages[2],Message::Assistant(answer) if answer.content=="[Task #91] 已备份")
        );
        assert!(matches!(&messages[3],Message::Assistant(answer)
            if answer.content==format!("[desktop_msg_id: {}]\n[Task #91] 已备份",ids[1])));
    }
    gui.close().await;
}

#[tokio::test]
async fn desktop_reply_interjects_into_its_run_and_targets_the_intermediate_reply_tool() {
    let temp = Temp::new();
    let release = Arc::new(Notify::new());
    let model = Script::new([
        Step::Wait(
            release.clone(),
            vec![call("reply", json!({"text":"先同步一条进展"}))],
        ),
        Step::Reply("处理完了"),
        Step::Reply("针对中间进展的补充"),
    ]);
    let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
    gui.send("start", "检查本周的工作").await;
    gui.event("reasoning").await;
    let owner_id = gui.event("message_saved").await["history_id"]
        .as_u64()
        .unwrap();
    gui.result(
        "send",
        Some(json!({"message_id":"extra","text":"只看周五", "reply_to":owner_id})),
    )
    .await;
    assert_eq!(gui.event("interjected").await["turn"], "start");
    release.notify_one();
    let progress = gui.event("message").await;
    assert_eq!(progress["kind"], "reply");
    let reply_id = progress["history_id"].as_u64().unwrap();
    assert_eq!(gui.event("turn_finished").await["text"], "处理完了");
    gui.result(
        "send",
        Some(json!({"message_id":"follow","text":"这条呢", "reply_to":reply_id})),
    )
    .await;
    gui.event("turn_finished").await;
    let history = gui.result("history", None).await;
    let items = history["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|item| item["text"] == "只看周五" && item["reply_to"]["id"] == owner_id)
    );
    assert!(
        items
            .iter()
            .any(|item| item["text"] == "这条呢" && item["reply_to"]["text"] == "先同步一条进展")
    );
    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(
            matches!(requests[1].messages.last().unwrap(), Message::User(text)
            if text.starts_with(&format!("{INTERJECTION_FRAME}[Desktop reply context."))
                && text.contains("> 检查本周的工作") && text.ends_with("只看周五"))
        );
        assert!(requests[2].messages.iter().any(|message| matches!(message, Message::Tool(result)
            if result.name == "reply" && result.content == format!("[desktop_msg_id: {reply_id}]\nSent."))));
        assert!(
            matches!(requests[2].messages.last().unwrap(), Message::User(text)
            if text.contains("> 先同步一条进展") && text.ends_with("这条呢"))
        );
    }
    gui.close().await;
}

#[tokio::test]
async fn desktop_replays_telegram_reply_context_without_changing_history() {
    use crate::{
        owner_scope::TelegramPolicy,
        reply_context::{SentTarget, record_sent},
    };

    let temp = Temp::new();
    let model = Script::new([Step::Reply("Desktop answer")]);
    let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
    let app = &gui.server.app;
    let channel = format!("telegram:{USER}");
    app.set_telegram_policy(TelegramPolicy {
        enabled: true,
        sole_allowed_user: Some(USER),
    })
    .await;
    let scope = app
        .owner_scope
        .resolve_telegram(&app.topics, USER, USER, true)
        .await
        .unwrap();
    assert_eq!(scope.space, OWNER_SPACE);
    app.agent.tape("owner~topics").event("topic_open", json!({
        "topic":1, "tape":OWNER_SPACE, "at":now(), "fallback_title":"Telegram topic", "channel":channel
    })).await.unwrap();
    let tape = app.agent.tape(OWNER_SPACE);
    tape.append(
        EntryKind::Message(Message::User("Telegram question".into())),
        json!({
            "run_id":"telegram-run", "channel":channel, "tg_message_id":10
        }),
    )
    .await
    .unwrap();
    let answer = tape
        .append(
            EntryKind::Message(Message::Assistant(AssistantMessage {
                content: "Earlier Telegram answer".into(),
                ..Default::default()
            })),
            json!({"run_id":"telegram-run"}),
        )
        .await
        .unwrap();
    record_sent(
        &tape,
        &channel,
        &[11],
        SentTarget::Assistant {
            entry_id: answer.id,
        },
    )
    .await;
    tape.append(EntryKind::Message(Message::User("Telegram follow-up".into())), json!({
        "run_id":"telegram-follow-up", "channel":channel, "tg_message_id":12,
        "reply_to":{"channel":channel, "message_id":11, "from_bot":true, "text":"Telegram quote text"}
    })).await.unwrap();

    gui.send("desktop-follow-up", "Continue on Desktop").await;
    assert_eq!(gui.event("turn_finished").await["text"], "Desktop answer");
    {
        let requests = model.requests.lock().unwrap();
        let messages = &requests[0].messages;
        assert!(matches!(&messages[1], Message::Assistant(assistant)
            if assistant.content == "[telegram_msg_id: 11]\nEarlier Telegram answer"));
        assert!(matches!(&messages[2], Message::User(text)
            if text.contains("> Telegram quote text") && text.ends_with("Telegram follow-up")));
        assert_eq!(
            messages.last().unwrap(),
            &Message::User("Continue on Desktop".into())
        );
    }
    let history = gui.result("history", None).await;
    let items = history["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["text"], "Continue on Desktop");
    assert_eq!(items[1]["text"], "Desktop answer");
    assert!(!history.to_string().contains("telegram_msg_id"));
    assert!(!history.to_string().contains("telegram_sent"));
    assert!(!history.to_string().contains("Telegram quote text"));
    gui.close().await;
}

#[tokio::test]
async fn streams_reset_for_the_active_desktop_step_before_the_recovered_reply() {
    let temp = Temp::new();
    let script = Script::new([Step::RetriedReply("Recovered reply")]);
    let (mut gui, _) = Gui::start(&temp, script, false).await;
    gui.send("retry", "Start").await;
    assert_eq!(gui.event("turn_started").await["turn"], "retry");
    let step = gui.event("step_started").await;
    assert_eq!(step["turn"], "retry");
    assert_eq!(step["step"], 1);

    for expected in [
        json!({"event":"reasoning", "turn":"retry", "step":1, "delta":"Partial reasoning"}),
        json!({"event":"text", "turn":"retry", "step":1, "delta":"Partial reply"}),
        json!({"event":"step_reset", "turn":"retry", "step":1}),
        json!({"event":"reasoning", "turn":"retry", "step":1, "delta":"Recovered reasoning"}),
        json!({"event":"text", "turn":"retry", "step":1, "delta":"Recovered reply"}),
        json!({"event":"turn_finished", "turn":"retry", "text":"Recovered reply", "error":null, "cancelled":false}),
    ] {
        let frame = gui
            .find(|frame| {
                matches!(
                    frame["event"].as_str(),
                    Some("reasoning" | "text" | "step_reset" | "turn_finished")
                )
            })
            .await;
        assert_eq!(frame, expected);
    }
    gui.close().await;
}

#[tokio::test]
async fn streams_turns_and_only_interjects_before_a_command_barrier() {
    let temp = Temp::new();
    let release = Arc::new(Notify::new());
    let progress = "桌面".repeat(2_100);
    let script = Script::new([
        Step::Wait(
            release.clone(),
            vec![
                call("reply", json!({"text": progress})),
                call("missing_offline_tool", json!({"date":"today"})),
            ],
        ),
        Step::Reply("Final reply"),
        Step::Reply("After command"),
    ]);
    let (mut gui, _) = Gui::start(&temp, script.clone(), false).await;
    gui.send("one", "start").await;
    assert_eq!(gui.event("turn_started").await["turn"], "one");
    let step1 = gui.event("step_started").await;
    assert_eq!(
        step1,
        json!({"event":"step_started", "turn":"one", "step":1, "at":step1["at"]})
    );
    assert_eq!(
        gui.event("reasoning").await,
        json!({"event":"reasoning", "turn":"one", "step":1, "delta":"checking"})
    );
    gui.send("two", "progress?").await;
    gui.send("command", "/mcp").await;
    gui.send("three", "after the command").await;
    assert!(matches!(
        gui.judge.requests.lock().unwrap().last().unwrap().messages.as_slice(),
        [Message::User(excerpt)] if excerpt.contains("Active prompt: start\nPending interjection: progress?\n")
    ));
    assert_eq!(gui.result("state", None).await["queued"], 2);
    let queued = gui
        .find(|frame| frame["event"] == "activity" && frame["queued"] == 2)
        .await;
    assert_eq!(queued["busy"], true);
    assert!(queued.get("turn").is_none());
    release.notify_one();

    assert_eq!(
        gui.event("text").await["delta"],
        "Checking the saved records"
    );
    let metrics = gui.event("step_updated").await;
    assert_eq!(
        metrics,
        json!({
            "event":"step_updated", "turn":"one", "step":1,
            "llm_duration_ms":metrics["llm_duration_ms"], "usage":{"input_tokens":50,"output_tokens":6},
        })
    );
    assert!(metrics["llm_duration_ms"].is_u64());
    assert!(
        !gui.saved
            .iter()
            .any(|frame| frame["event"] == "tool_started")
    );
    let start = gui.event("tool_started").await;
    assert_eq!(start["call_id"], "call-reply");
    assert_eq!(start["step"], 1);
    assert_eq!(start["summary"], format!("{}桌…", "桌面".repeat(59)));
    assert!(start["at"].is_u64());
    assert_eq!(start["arguments"].as_str().unwrap().chars().count(), 4_000);
    assert_eq!(start["arguments_truncated"], true);
    assert!(start["arguments"].as_str().unwrap().ends_with('…'));
    let missing = gui.event("tool_started").await;
    assert_eq!(missing["name"], "missing_offline_tool");
    assert!(missing.get("summary").is_none());
    let reply = gui.event("message").await;
    assert_eq!(reply["kind"], "reply");
    assert_eq!(reply["turn"], "one");
    assert_eq!(reply["text"], progress);
    assert!(reply["at"].is_u64());
    let finish = gui.event("tool_finished").await;
    assert_eq!(finish["name"], "reply");
    assert_eq!(finish["is_error"], false);
    assert_eq!(finish["step"], 1);
    assert!(finish["at"].as_u64() >= start["at"].as_u64());
    assert!(finish["duration_ms"].is_u64());
    assert!(finish.get("output_truncated").is_none());
    assert_eq!(gui.event("tool_finished").await["is_error"], true);
    let interjected = gui.event("interjected").await;
    assert_eq!(interjected["turn"], "one");
    assert_eq!(interjected["message_id"], "two");
    let end1 = gui.event("step_finished").await;
    assert_eq!(end1["step"], 1);
    assert_eq!(end1["status"], "done");
    assert!(end1["duration_ms"].as_u64() >= end1["llm_duration_ms"].as_u64());
    assert_eq!(end1["llm_duration_ms"], metrics["llm_duration_ms"]);
    assert_eq!(end1["usage"], json!({"input_tokens":50,"output_tokens":6}));
    let step2 = gui.event("step_started").await;
    assert_eq!(step2["step"], 2);
    assert_eq!(
        gui.event("text").await,
        json!({"event":"text", "turn":"one", "step":2, "delta":"Final reply"})
    );
    let end2 = gui.event("step_finished").await;
    assert_eq!(end2["step"], 2);
    assert_eq!(end2["status"], "done");
    assert!(
        !gui.saved
            .iter()
            .any(|frame| frame["event"] == "step_updated")
    );
    assert!(
        !gui.saved
            .iter()
            .any(|frame| frame["event"] == "turn_finished" && frame["turn"] == "one")
    );
    assert_eq!(
        gui.event("turn_finished").await,
        json!({
            "event":"turn_finished", "turn":"one", "text":"Final reply", "error":null, "cancelled":false,
        })
    );
    assert_eq!(gui.event("turn_started").await["turn"], "command");
    let command = gui.event("turn_finished").await;
    assert!(command["text"].as_str().unwrap().contains("MCP 未配置"));
    assert_eq!(gui.event("turn_started").await["turn"], "three");
    assert_eq!(gui.event("turn_finished").await["text"], "After command");
    {
        let requests = script.requests.lock().unwrap();
        assert!(
            matches!(requests[1].messages.last(), Some(Message::User(text))
            if text == &format!("{INTERJECTION_FRAME}progress?"))
        );
        assert_eq!(requests.len(), 3);
    }

    let history = gui.result("history", None).await;
    let items = history["items"].as_array().unwrap();
    assert_eq!(items.len(), 7);
    assert_eq!(items[0]["role"], "owner");
    assert_eq!(items[1]["source"], "reply");
    assert_eq!(items[1]["text"], progress);
    assert_eq!(
        items[1]["tools"],
        json!([
            {"name":"reply", "is_error":false}, {"name":"missing_offline_tool", "is_error":true},
        ])
    );
    assert_eq!(items[2]["text"], "progress?");
    assert_eq!(items[2]["interjected"], true);
    assert!(items[3].get("tools").is_none());
    assert!(items[4]["text"].as_str().unwrap().contains("MCP 未配置"));
    assert_eq!(items[6]["text"], "After command");
    assert!(items[6].get("tools").is_none());
    assert!(items[6].get("trace").is_none());
    let stage_trace = &items[1]["trace"];
    assert_eq!(stage_trace["status"], "ok");
    assert_eq!(stage_trace["steps"][0]["step"], 1);
    assert_eq!(stage_trace["steps"][0]["reasoning"], "checking");
    assert_eq!(
        stage_trace["steps"][0]["note"],
        "Checking the saved records"
    );
    assert_eq!(
        stage_trace["steps"][0]["tools"][0]["arguments"],
        start["arguments"]
    );
    assert_eq!(stage_trace["steps"][0]["tools"][1]["status"], "error");
    let trace = &items[3]["trace"];
    assert_eq!(trace["status"], "ok");
    assert_eq!(trace["usage"], end1["usage"]);
    assert_eq!(trace["steps"][0]["step"], 2);
    for frame in [&step1, &end1, &step2, &end2, &start, &finish, &history] {
        let serialized = frame.to_string();
        for hidden in ["\"topic\"", "\"topic_title\"", "\"run_id\"", "话题", "〔"] {
            assert!(
                !serialized.contains(hidden),
                "{hidden} appeared in the desktop stream"
            );
        }
    }
    let older = gui
        .result("history", Some(json!({"before":items[3]["id"], "limit":1})))
        .await;
    assert_eq!(older, json!({"items":[items[2]], "more":true}));
    gui.close().await;
}

#[tokio::test]
async fn model_failure_closes_the_desktop_step_before_the_turn() {
    let temp = Temp::new();
    let (mut gui, _) = Gui::start(&temp, Script::new([Step::Fail]), false).await;
    gui.send("fail", "Check the model").await;
    assert_eq!(gui.event("step_started").await["step"], 1);
    let step = gui.event("step_finished").await;
    assert_eq!(step["status"], "error");
    assert!(step["duration_ms"].is_u64());
    assert!(step.get("llm_duration_ms").is_none());
    assert!(
        !gui.saved
            .iter()
            .any(|frame| frame["event"] == "turn_finished")
    );
    let turn = gui.event("turn_finished").await;
    assert_eq!(step["error"], "model call failed (offline model failure)");
    assert_eq!(step["error"], turn["error"]);
    gui.close().await;
}

#[tokio::test]
async fn shell_approvals_and_stop_close_prompts_without_dropping_queued_turns() {
    let temp = Temp::new();
    let script = Script::new([
        shell_call(if cfg!(windows) {
            "[Console]::Write('desktop shell ok ' + ('0' * 8010))"
        } else {
            "printf 'desktop shell ok '; printf '%08010d' 0"
        }),
        Step::Reply("Allowed"),
        shell_call("touch should-not-exist"),
        Step::Reply("Denied"),
        shell_call("touch cancelled-shell"),
    ]);
    let (mut gui, ready) = Gui::start(&temp, script, true).await;
    assert_eq!(ready["features"]["shell"], "ask");

    gui.send("allow", "Run a local check").await;
    let prompt = gui.event("prompt").await;
    assert_eq!(prompt["source"], json!({"turn":"allow"}));
    assert!(prompt.get("topic_title").is_none());
    assert!(prompt.get("topic").is_none());
    assert!(!prompt["html"].as_str().unwrap().contains("话题："));
    assert!(
        prompt["html"]
            .as_str()
            .unwrap()
            .contains("<b>Shell 命令请求</b>")
    );
    assert!(
        prompt["html"]
            .as_str()
            .unwrap()
            .contains("desktop shell ok")
    );
    assert!(prompt["hint"].as_str().unwrap().contains("告诉 Cortana"));
    assert_eq!(
        prompt["buttons"],
        json!([[{"label":"允许","data":"allow"},{"label":"暂时允许","data":"session"},{"label":"拒绝","data":"deny"}]])
    );
    assert!(!prompt["html"].as_str().unwrap().contains("话题"));
    assert_eq!(
        gui.result("prompts", None).await["prompts"],
        json!([prompt])
    );
    gui.result(
        "answer",
        Some(json!({"prompt_id":prompt["prompt_id"], "button":"allow"})),
    )
    .await;
    let closed = gui.event("prompt_closed").await;
    assert_eq!(closed["prompt_id"], prompt["prompt_id"]);
    assert!(closed["html"].as_str().unwrap().contains("<b>已允许</b>"));
    let finish = gui.event("tool_finished").await;
    assert_eq!(finish["is_error"], false);
    assert_eq!(finish["output_truncated"], true);
    assert_eq!(finish["output"].as_str().unwrap().chars().count(), 8_000);
    assert!(
        finish["output"]
            .as_str()
            .unwrap()
            .contains("desktop shell ok")
    );
    assert_eq!(gui.event("turn_finished").await["text"], "Allowed");

    gui.send("deny", "Create a file").await;
    let prompt = gui.event("prompt").await;
    gui.result(
        "answer",
        Some(json!({"prompt_id":prompt["prompt_id"], "text":"Use <dry run>"})),
    )
    .await;
    assert!(
        gui.event("prompt_closed").await["html"]
            .as_str()
            .unwrap()
            .contains("<b>已拒绝：Use &lt;dry run&gt;</b>")
    );
    let finish = gui.event("tool_finished").await;
    assert_eq!(finish["is_error"], true);
    assert!(finish["output"].as_str().unwrap().contains("Use <dry run>"));
    assert_eq!(gui.event("turn_finished").await["text"], "Denied");
    assert!(!temp.0.join("home/should-not-exist").exists());

    gui.send("cancel", "Start another shell turn").await;
    let prompt = gui.event("prompt").await;
    gui.send("queued", "/start").await;
    let state = gui.result("state", None).await;
    assert_eq!(state["turns"], json!(["cancel"]));
    assert_eq!(state["queued"], 1);
    assert_eq!(
        gui.result("stop", Some(json!({"turn":"cancel"}))).await,
        json!({"stopped": ["cancel"]})
    );
    assert_eq!(
        gui.event("prompt_closed").await,
        json!({
            "event":"prompt_closed", "prompt_id":prompt["prompt_id"], "html":null,
        })
    );
    let stopped = gui
        .find(|frame| frame["event"] == "step_finished" && frame["turn"] == "cancel")
        .await;
    assert_eq!(stopped["step"], 1);
    assert_eq!(stopped["status"], "interrupted");
    assert!(stopped["duration_ms"].is_u64());
    assert_eq!(
        gui.find(|frame| frame["event"] == "turn_finished" && frame["turn"] == "cancel")
            .await,
        json!({
            "event":"turn_finished", "turn":"cancel", "text":null, "error":null, "cancelled":true,
        })
    );
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "Hi, I'm Cortana. Send me a message to get started."
    );
    assert_eq!(gui.result("prompts", None).await, json!({"prompts": []}));
    assert_eq!(
        gui.request(
            "answer",
            Some(json!({"prompt_id":prompt["prompt_id"], "button":"allow"}))
        )
        .await["error"],
        "Unknown or closed prompt"
    );
    assert!(!temp.0.join("home/cancelled-shell").exists());
    gui.close().await;
}

#[tokio::test]
async fn tasks_list_all_origins_and_only_cancel_desktop_tasks() {
    let temp = Temp::new();
    let created = now();
    fs::write(temp.0.join("tasks.json"), json!({
        "next_id":5,
        "tasks":[
            {"id":3, "origin":"cli", "prompt":"Terminal task", "created":created, "start":{"delay":60}, "next":created + 3_600_000, "every_minutes":null},
            {"id":1, "origin":"desktop", "prompt":"Desktop task", "created":created, "start":"now", "next":created, "every_minutes":null},
            {"id":2, "origin":"telegram:0", "prompt":"Bot task", "created":created, "start":{"at":created + 60_000}, "next":created + 60_000, "every_minutes":null},
            {"id":4, "origin":"desktop", "prompt":"Later desktop task", "created":created, "start":{"delay":120}, "next":created + 7_200_000, "every_minutes":null},
        ]
    }).to_string()).unwrap();
    let script = Script::new([
        shell_call("printf 'desktop task'"),
        Step::Reply("Backup checked"),
    ]);
    let (mut gui, _) = Gui::start(&temp, script, true).await;
    let prompt = gui.event("prompt").await;
    assert!(prompt["html"].as_str().unwrap().contains("来源：后台任务"));
    let tasks = gui.result("tasks", None).await;
    let tasks = tasks["tasks"].as_array().unwrap();
    assert_eq!(
        tasks
            .iter()
            .map(|task| task["id"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
    assert_eq!(tasks[0]["running"], true);
    assert_eq!(gui.result("state", None).await["tasks_running"], 1);
    assert_eq!(tasks[0]["start"], "now");
    assert_eq!(tasks[1]["start"], "at");
    assert_eq!(tasks[2]["start"], "delay");
    assert_eq!(tasks[0]["cancellable"], true);
    for id in [2, 3] {
        assert_eq!(tasks[id - 1]["cancellable"], false);
        assert_eq!(tasks[id - 1]["running"], false);
        let error = gui.request("task_cancel", Some(json!({"id":id}))).await;
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .contains("Ask Cortana there"),
            "{error}"
        );
    }
    assert_eq!(
        gui.result("task_cancel", Some(json!({"id":4}))).await,
        json!({"cancelled":true})
    );
    assert_eq!(
        gui.result("task_cancel", Some(json!({"id":4}))).await,
        json!({"cancelled":false})
    );
    gui.result(
        "answer",
        Some(json!({"prompt_id":prompt["prompt_id"], "button":"allow"})),
    )
    .await;
    let delivered = gui.event("message").await;
    assert_eq!(delivered["kind"], "task");
    assert_eq!(delivered["text"], "[Task #1] Backup checked");
    let page = gui.result("history", None).await;
    assert_eq!(page["items"][0]["source"], "task");
    assert_eq!(page["items"][0]["text"], delivered["text"]);
    gui.close().await;
}

#[tokio::test]
async fn retrying_one_shot_reports_sanitized_progress_and_resumes_on_desktop_restart() {
    let temp = Temp::new();
    let created = now();
    fs::write(temp.0.join("tasks.json"), json!({
        "next_id":2,
        "tasks":[{"id":1, "origin":"desktop", "prompt":"Check scheduled work", "created":created, "start":"now", "next":created, "every_minutes":null}]
    }).to_string()).unwrap();
    let script = Script::new([
        Step::Calls(vec![call("task_list", json!({}))]),
        Step::ModelFailure(ModelError::http(
            529,
            "overloaded at https://example.test/private?api_key=key-example with Bearer token-example",
            true,
        )),
    ]);
    let (mut gui, _) = Gui::start(&temp, script, false).await;
    let finished = gui.event("task_finished").await;
    let step = gui
        .find(|frame| frame["event"] == "task_step_finished" && frame["status"] == "error")
        .await;
    let retry_at = finished["retry"]["next_retry"].as_i64().unwrap();
    assert!(retry_at > now() as i64);
    let retry = json!({
        "attempts":1, "max_attempts":9, "next_retry":retry_at, "status":529,
        "error":"上游服务错误（HTTP 529）",
    });
    assert_eq!(finished["task"], 1);
    assert_eq!(finished["outcome"], "retrying");
    assert_eq!(finished["retry"], retry);
    assert_eq!(finished["error"], retry["error"]);
    assert_eq!(step["error"], retry["error"]);

    let snapshot = gui.result("tasks", None).await;
    let tasks = snapshot["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["id"], 1);
    assert_eq!(tasks[0]["running"], false);
    assert_eq!(tasks[0]["pending_delivery"], false);
    assert_eq!(tasks[0]["cancellable"], true);
    assert_eq!(tasks[0]["retry"], retry);
    assert!(snapshot["seq"].as_u64().unwrap() >= finished["seq"].as_u64().unwrap());
    gui.close().await;

    let script = Script::new([Step::Reply("Recovered")]);
    let (mut gui, _) = Gui::start(&temp, script.clone(), false).await;
    assert_eq!(gui.event("task_started").await["resumed"], true);
    assert_eq!(gui.event("message").await["text"], "[Task #1] Recovered");
    assert_eq!(gui.event("task_finished").await["outcome"], "completed");
    assert_eq!(gui.result("tasks", None).await["tasks"], json!([]));
    {
        let requests = script.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let [
            Message::User(prompt),
            Message::Assistant(_),
            Message::Tool(result),
        ] = requests[0].messages.as_slice()
        else {
            panic!("expected the original prompt and the saved tool result")
        };
        assert!(prompt.ends_with("Check scheduled work"));
        assert_eq!(result.name, "task_list");
    }
    gui.close().await;
}

#[tokio::test]
async fn cancelled_background_task_abandons_its_prompt() {
    let temp = Temp::new();
    let created = now();
    fs::write(temp.0.join("tasks.json"), json!({
        "next_id":2,
        "tasks":[{"id":1, "origin":"desktop", "prompt":"Background work", "created":created, "start":"now", "next":created, "every_minutes":null}]
    }).to_string()).unwrap();
    let script = Script::new([shell_call("touch cancelled-task")]);
    let (mut gui, _) = Gui::start(&temp, script, true).await;
    let prompt = gui.event("prompt").await;
    assert_eq!(gui.result("stop", None).await, json!({"stopped": []}));
    assert_eq!(
        gui.result("task_cancel", Some(json!({"id":1}))).await,
        json!({"cancelled":true})
    );
    assert_eq!(
        gui.event("prompt_closed").await,
        json!({
            "event":"prompt_closed", "prompt_id":prompt["prompt_id"], "html":null,
        })
    );
    let tasks = gui.result("tasks", None).await;
    assert_eq!(tasks["tasks"], json!([]));
    assert!(tasks["seq"].as_u64().is_some_and(|seq| seq > 0));
    assert!(!temp.0.join("home/cancelled-task").exists());
    gui.close().await;
}

#[tokio::test]
async fn multi_select_and_free_text_use_the_same_desktop_prompt_surface() {
    let temp = Temp::new();
    let (mut gui, _) = Gui::start(&temp, Script::new([]), false).await;
    let owner = gui.server.outbox.0.clone();
    let requester = owner.clone();
    let run = RunContext {
        tape: gui.server.app.agent.tape(DESKTOP_TAPE),
        run_id: "offline".into(),
        state: Arc::default(),
        step: 1,
    };
    cortana_mcp::Owner::notify(&*owner, &run, "An MCP notice")
        .await
        .unwrap();
    let notice = gui.event("message").await;
    assert_eq!(notice["kind"], "notice");
    assert_eq!(notice["text"], "An MCP notice");
    let question = tokio::spawn(async move {
        ClaudeApprover::answer(
            &*requester,
            &ToolContext {
                run,
                call: call("claude_code", json!({})),
            },
            &SessionInfo {
                id: "session".into(),
                title: "Offline question".into(),
                cwd: "/tmp".into(),
            },
            &Question {
                question: "Choose one or more".into(),
                header: "Choice".into(),
                options: ["First", "Second"]
                    .into_iter()
                    .map(|label| Choice {
                        label: label.into(),
                        description: String::new(),
                    })
                    .collect(),
                multi_select: true,
            },
            &mut cortana_claude_code::OwnerWait::default(),
        )
        .await
    });
    let prompt = gui.event("prompt").await;
    let id = &prompt["prompt_id"];
    gui.result("answer", Some(json!({"prompt_id":id, "button":"submit"})))
        .await;
    assert_eq!(
        gui.result("prompts", None).await["prompts"][0]["prompt_id"],
        *id
    );
    gui.result("answer", Some(json!({"prompt_id":id, "button":"option-1"})))
        .await;
    let updated = gui.event("prompt_updated").await;
    assert_eq!(updated["prompt_id"], *id);
    assert_eq!(updated["buttons"][1][0]["label"], "☑ Second");
    assert_eq!(
        gui.result("prompts", None).await["prompts"][0]["buttons"],
        updated["buttons"]
    );
    gui.result("answer", Some(json!({"prompt_id":id, "button":"submit"})))
        .await;
    assert!(
        gui.event("prompt_closed").await["html"]
            .as_str()
            .unwrap()
            .contains("回答：Second")
    );
    assert_eq!(question.await.unwrap().as_deref(), Some("Second"));

    let answer = tokio::spawn(async move {
        owner
            .ask(DESKTOP_TAPE, "Team <required>?", &PromptContext::default())
            .await
    });
    let prompt = gui.event("prompt").await;
    assert!(
        prompt["html"]
            .as_str()
            .unwrap()
            .contains("Team &lt;required&gt;?")
    );
    gui.result(
        "answer",
        Some(json!({"prompt_id":prompt["prompt_id"], "text":"  core  "})),
    )
    .await;
    gui.event("prompt_closed").await;
    assert_eq!(answer.await.unwrap().unwrap(), Some("  core  ".into()));
    gui.close().await;
}

#[tokio::test]
async fn manual_sleep_waits_for_work_and_leaves_other_requests_responsive() {
    let temp = Temp::new();
    let release = Arc::new(Notify::new());
    let script = Script::new([
        Step::Wait(release.clone(), Vec::new()),
        Step::Reply("Memory summary"),
    ]);
    let (mut gui, _) = Gui::start(&temp, script.clone(), false).await;
    gui.send("work", "A task-free conversation turn").await;
    gui.event("reasoning").await;
    let sleep = gui.write("sleep", None).await;
    assert_eq!(gui.result("status", None).await["tape"], DESKTOP_TAPE);
    assert_eq!(gui.result("state", None).await["sleeping"], false);
    assert_eq!(script.requests.lock().unwrap().len(), 1);
    release.notify_one();
    gui.event("turn_finished").await;
    assert!(
        gui.response(sleep).await["result"]["summary"]
            .as_str()
            .unwrap()
            .ends_with("Memory summary")
    );
    gui.close().await;
}

#[tokio::test]
async fn transcript_methods_merge_conversations_and_keep_global_cursor_boundaries() {
    let temp = Temp::new();
    let (mut gui, _) = Gui::start(&temp, Script::new([]), false).await;
    let store = &gui.server.store;
    let long = format!("{}Élan needle {}", "点".repeat(350), "中".repeat(300));
    // Tape-local IDs intentionally collide, while the conversation sequences have gaps.
    for (tape, text, meta) in [
        ("desktop", "First", Value::Null),
        ("other", "Élan without the other term", Value::Null),
        (
            "desktop~t2",
            "Élan needle hidden by metadata",
            json!({"source":"retopic"}),
        ),
        (
            "desktop~topics",
            "Élan needle hidden in ledger",
            Value::Null,
        ),
        ("desktop~t2", long.as_str(), Value::Null),
    ] {
        Tape::new(tape, store.clone())
            .append(EntryKind::Message(Message::User(text.into())), meta)
            .await
            .unwrap();
    }
    let desktop = Tape::new(DESKTOP_TAPE, store.clone());
    desktop
        .event("record", json!({"details": "长".repeat(4001)}))
        .await
        .unwrap();
    Tape::new("desktop~t3", store.clone())
        .append(
            EntryKind::Message(Message::User(crate::hub::MOVE_IGNORE_FRAME.into())),
            Value::Null,
        )
        .await
        .unwrap();
    Tape::new("telegram:123~t2", store.clone())
        .append(
            EntryKind::Message(Message::User("Second needle".into())),
            Value::Null,
        )
        .await
        .unwrap();
    Tape::new("cortana:dream", store.clone())
        .handoff("topic", json!({"title":"seed"}))
        .await
        .unwrap();
    desktop
        .append(
            EntryKind::Message(Message::User("Last".into())),
            Value::Null,
        )
        .await
        .unwrap();
    desktop
        .event("topic_input", json!({"message_id":"internal"}))
        .await
        .unwrap();
    Tape::new("legacy_hidden", store.clone())
        .append(
            EntryKind::Message(Message::User("Legacy retopic".into())),
            json!({"source":"retopic"}),
        )
        .await
        .unwrap();
    Tape::new("legacy_hidden", store.clone())
        .event("topic_input", json!({"message_id":"hidden-only"}))
        .await
        .unwrap();

    let visible = store.transcript_tapes().await.unwrap();
    let first_at = visible
        .iter()
        .filter(|tape| matches!(tape.name.as_str(), "desktop" | "desktop~t2" | "desktop~t3"))
        .map(|tape| tape.first_at)
        .min()
        .unwrap();
    let last_at = visible
        .iter()
        .filter(|tape| matches!(tape.name.as_str(), "desktop" | "desktop~t2" | "desktop~t3"))
        .map(|tape| tape.last_at)
        .max()
        .unwrap();
    let result = gui.result("tapes", None).await;
    let tapes = result["tapes"].as_array().unwrap();
    assert_eq!(tapes.len(), 4);
    assert!(
        tapes
            .iter()
            .all(|tape| !tape["name"].as_str().unwrap().contains('~'))
    );
    assert!(!tapes.iter().any(|tape| tape["name"] == "legacy_hidden"));
    assert!(
        tapes
            .windows(2)
            .all(|window| window[0]["last_at"].as_u64() >= window[1]["last_at"].as_u64())
    );
    let desktop_summary = tapes.iter().find(|tape| tape["name"] == "desktop").unwrap();
    assert_eq!(
        desktop_summary,
        &json!({
            "name":"desktop", "entries":4, "first_at":first_at, "last_at":last_at,
        })
    );
    let all_desktop = gui
        .result(
            "transcript_read",
            Some(json!({"tape":"desktop", "limit":50})),
        )
        .await;
    assert_eq!(
        all_desktop["entries"].as_array().unwrap().len() as u64,
        desktop_summary["entries"].as_u64().unwrap()
    );
    assert!(tapes.iter().any(|tape| tape["name"] == "telegram:123"));
    assert!(tapes.iter().any(|tape| tape["name"] == "cortana:dream"));

    let hits = gui
        .result("transcript_search", Some(json!({"query":"ÉLAN NEEDLE"})))
        .await;
    let hits = hits["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    let hit = &hits[0];
    assert_eq!(hit["tape"], "desktop");
    assert_eq!(hit["id"], 5);
    let excerpt = hit["text"].as_str().unwrap();
    assert!(excerpt.contains("Élan needle"));
    assert_eq!(excerpt.chars().count(), 300);
    let selected = gui
        .result(
            "transcript_search",
            Some(json!({"query":"ÉLAN NEEDLE","tape":"desktop","limit":1})),
        )
        .await;
    assert_eq!(selected["hits"], json!([hit]));
    let telegram = gui
        .result(
            "transcript_search",
            Some(json!({"query":"needle","tape":"telegram:123"})),
        )
        .await;
    assert_eq!(telegram["hits"][0]["id"], 8);
    assert_eq!(telegram["hits"][0]["tape"], "telegram:123");
    let hidden = gui
        .result("transcript_search", Some(json!({"query":"请忽略"})))
        .await;
    assert_eq!(hidden["hits"], json!([]));

    for (cursor, ids, earlier, later) in [
        (json!({}), vec![6, 10], true, false),
        (json!({"before":6, "from":10}), vec![1, 5], false, true),
        (json!({"from":hit["id"]}), vec![5, 6], true, true),
        (json!({"from":7}), vec![10], true, false),
        (json!({"from":12}), vec![], true, false),
        (json!({"before":1}), vec![], false, true),
    ] {
        let mut params = json!({"tape":"desktop", "limit":2});
        params
            .as_object_mut()
            .unwrap()
            .extend(cursor.as_object().unwrap().clone());
        let page = gui.result("transcript_read", Some(params)).await;
        let entries = page["entries"].as_array().unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry["id"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(page["more_before"], earlier);
        assert_eq!(page["more_after"], later);
        if let Some(entry) = entries.iter().find(|entry| entry["id"] == 6) {
            assert_eq!(entry["text"].as_str().unwrap().chars().count(), 4_000);
        }
    }
    let dream = gui
        .result("transcript_read", Some(json!({"tape":"cortana:dream"})))
        .await;
    assert_eq!(dream["entries"][0]["kind"], "anchor");
    assert_eq!(dream["entries"][0]["name"], "context");
    assert_eq!(dream["entries"][0]["text"], "");
    for tape in ["desktop~topics", "desktop~t2"] {
        assert!(
            gui.request("transcript_read", Some(json!({"tape":tape})))
                .await["error"]
                .is_string()
        );
    }
    let history = gui.result("history", None).await;
    assert_eq!(
        history["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [1, 5, 10]
    );
    gui.close().await;
}

#[tokio::test]
async fn desktop_reads_saved_mcp_status_with_the_current_label() {
    let temp = Temp::new();
    let (mut gui, _) = Gui::start(&temp, Script::new([]), false).await;
    let saved = "MCP 服务器：notes\n本话题已挂载：notes__lookup";
    let tape = gui.server.app.agent.tape(DESKTOP_TAPE);
    tape.event(history::REPLY_EVENT, json!(saved))
        .await
        .unwrap();

    let timeline = gui.result("history", None).await;
    let expected = "MCP 服务器：notes\n当前已加载：notes__lookup";
    assert_eq!(timeline["items"][0]["text"], expected);
    let hits = gui
        .result(
            "transcript_search",
            Some(json!({"query":"当前已加载", "tape":"desktop"})),
        )
        .await;
    let records = gui
        .result(
            "transcript_read",
            Some(json!({"tape":"desktop", "from":hits["hits"][0]["id"]})),
        )
        .await;
    assert_eq!(records["entries"][0]["text"], json!(expected).to_string());
    assert!(matches!(&tape.entries().await.unwrap()[0].kind,
        EntryKind::Event { data, .. } if data == saved));
    gui.close().await;
}

#[tokio::test]
async fn reads_saved_claude_sessions_and_revokes_shared_mcp_approvals() {
    let temp = Temp::new();
    fs::write(
        temp.0.join("config.toml"),
        r#"
[model]
name = "scripted"
[sleep]
idle_minutes = 0
[code_agent]
default = "codex"
[claude_code]
command = "unused-test-command"
[codex]
approval = "ask"
[mcp.servers.local]
command = "unused-test-command"
description = "Offline fixture"
[mcp.servers.disabled]
enabled = false
"#,
    )
    .unwrap();
    fs::write(
        temp.0.join("claude-code-sessions.json"),
        json!([
            {"id":"one", "title":"First", "cwd":temp.0, "created":1, "last_used":2, "turns":1,
                "context_tokens":300, "last_prompt":"Inspect", "last_result":"Done"},
            {"id":"two", "title":"Second", "cwd":temp.0, "created":1, "last_used":3, "turns":0,
                "context_tokens":0, "last_prompt":"", "last_result":""},
        ])
        .to_string(),
    )
    .unwrap();
    fs::write(
        temp.0.join("mcp-approvals.json"),
        json!({
            "version":1, "tools":{"local__example":{"hash":"placeholder", "at":1}},
            "sites":{"local/example.test":{"at":2}},
        })
        .to_string(),
    )
    .unwrap();
    let (mut gui, ready) = Gui::start(&temp, Script::new([]), false).await;
    assert_eq!(ready["features"]["claude_code"], true);
    assert_eq!(ready["features"]["mcp"], true);
    let sessions = gui.result("claude_sessions", None).await;
    assert_eq!(sessions["enabled"], true);
    assert_eq!(
        sessions["sessions"][0],
        json!({
            "id":"two", "title":"Second", "cwd":temp.0, "last_used":3, "turns":0,
            "context_tokens":null, "last_request":null, "last_reply":null, "running":false,
        })
    );
    assert_eq!(sessions["sessions"][1]["last_request"], "Inspect");
    assert_eq!(sessions["sessions"][1]["last_reply"], "Done");
    assert_eq!(ready["features"]["code_agent"]["layerfs"]["enabled"], false);
    let mut code_agent_feat = ready["features"]["code_agent"].clone();
    code_agent_feat.as_object_mut().unwrap().remove("layerfs");
    assert_eq!(
        code_agent_feat,
        json!({
            "configured_default":"codex", "default":"codex", "agents":[
                {"id":"claude_code","label":"Claude Code","enabled":true,"approval":"auto"},
                {"id":"codex","label":"Codex","enabled":true,"approval":"ask"},
                {"id":"dsh","label":"DeepSeek Harness","enabled":false,"approval":null}
            ]
        })
    );
    fs::write(
        temp.0.join("codex-sessions.json"),
        json!([
            {"id":"two", "title":"Shared ID", "cwd":temp.0, "created":1,"last_used":4,"turns":2,
            "context_tokens":73, "last_prompt":"Check","last_result":"OK"}
        ])
        .to_string(),
    )
    .unwrap();
    let all = gui.result("code_sessions", None).await;
    assert_eq!(all["default_agent"], "codex");
    assert_eq!(all["enabled"], true);
    assert_eq!(all["sessions"].as_array().unwrap().len(), 3);
    assert_eq!(
        all["sessions"][0],
        json!({
            "agent":"codex","agent_label":"Codex","id":"two","title":"Shared ID","cwd":temp.0,
            "last_used":4,"turns":2,"context_tokens":73,"last_request":"Check","last_reply":"OK","running":false
        })
    );
    assert_eq!(all["sessions"][1]["agent"], "claude_code");
    assert_eq!(all["sessions"][1]["id"], "two");
    assert_eq!(all["sessions"][2]["id"], "one");
    let mcp = gui.result("mcp_status", None).await;
    assert_eq!(mcp["configured"], 2);
    assert_eq!(mcp["enabled_servers"], 1);
    assert_eq!(mcp["servers"][0]["description"], "Offline fixture");
    assert_eq!(mcp["servers"][0]["state"], "idle");
    assert_eq!(mcp["servers"][0]["tools_total"], 0);
    assert_eq!(mcp["approvals"], json!(["local__example"]));
    assert_eq!(mcp["sites"], json!(["local/example.test"]));
    let remove = gui.result("mcp_revoke", Some(json!({"all":true}))).await;
    assert_eq!(
        remove["removed"],
        json!(["local/example.test", "local__example"])
    );
    let mcp = gui.result("mcp_status", None).await;
    assert_eq!(mcp["approvals"], json!([]));
    assert_eq!(mcp["sites"], json!([]));
    gui.close().await;
}

#[tokio::test]
async fn step_finished_precedes_delayed_compaction_interjection_and_cancel() {
    struct CompactionModel {
        compact_started: Arc<Notify>,
        compact_release: Arc<Notify>,
        conversation_calls: AtomicUsize,
    }

    #[async_trait]
    impl Model for CompactionModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            if request.system.starts_with("Write a checkpoint") {
                self.compact_started.notify_one();
                self.compact_release.notified().await;
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "Checkpoint after step 1".into(),
                        ..Default::default()
                    },
                    usage: Usage::default(),
                });
            }
            let turn = self.conversation_calls.fetch_add(1, Ordering::SeqCst);
            match turn {
                0 | 2 => Ok(LlmResponse {
                    message: AssistantMessage {
                        content: "x".repeat(50_000),
                        tool_calls: vec![call("memory_search", json!({"query": "backup"}))],
                        ..Default::default()
                    },
                    usage: Usage {
                        input_tokens: 70_000,
                        output_tokens: 12,
                    },
                }),
                1 => {
                    on_delta(Delta::Text("Compacted final reply".into()));
                    Ok(LlmResponse {
                        message: AssistantMessage {
                            content: "Compacted final reply".into(),
                            ..Default::default()
                        },
                        usage: Usage {
                            input_tokens: 40,
                            output_tokens: 5,
                        },
                    })
                }
                _ => unreachable!("unexpected model call {turn}"),
            }
        }
    }

    let compact_started = Arc::new(Notify::new());
    let compact_release = Arc::new(Notify::new());
    let model = Arc::new(CompactionModel {
        compact_started: compact_started.clone(),
        compact_release: compact_release.clone(),
        conversation_calls: AtomicUsize::new(0),
    });
    let temp = Temp::new();
    let (mut gui, _) = Gui::start(&temp, model, false).await;

    // Turn 1: Step 1 finishes its tool BEFORE delayed in-run compaction & interjection.
    gui.send("t1", "Start work").await;
    assert_eq!(gui.event("step_started").await["step"], 1);
    assert_eq!(gui.event("tool_started").await["name"], "memory_search");
    assert_eq!(gui.event("tool_finished").await["name"], "memory_search");

    // Wait until Compactor is actively paused in flight, then verify step_finished ALREADY arrived!
    compact_started.notified().await;
    let end1 = gui.event("step_finished").await;
    assert_eq!(end1["turn"], "t1");
    assert_eq!(end1["step"], 1);
    assert_eq!(end1["status"], "done");
    let live_step1_ms = end1["duration_ms"].as_u64().unwrap();

    // Hold compaction for 140ms and send an interjection while Compactor is running.
    tokio::time::sleep(Duration::from_millis(140)).await;
    gui.send("mid", "also note this").await;
    let interjected = gui.event("interjected").await;
    assert_eq!(interjected["turn"], "t1");
    assert_eq!(interjected["message_id"], "mid");
    compact_release.notify_one();

    let step2 = gui.event("step_started").await;
    assert_eq!(step2["turn"], "t1");
    assert_eq!(step2["step"], 2);
    assert_eq!(step2["compacted"], true);
    let end2 = gui.event("step_finished").await;
    assert_eq!(end2["step"], 2);
    assert_eq!(end2["status"], "done");
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "Compacted final reply"
    );

    // Step 1 live duration must NOT include the 140ms compaction pause, matching SQLite history.
    assert!(
        live_step1_ms < 120,
        "live step 1 duration {live_step1_ms}ms included compaction delay"
    );
    let timeline = gui.result("history", None).await;
    let items = timeline["items"].as_array().unwrap();
    let pre_item = items
        .iter()
        .find(|item| item["source"] == "progress")
        .unwrap();
    let hist_step1_ms = pre_item["trace"]["steps"][0]["duration_ms"]
        .as_u64()
        .unwrap();
    assert!(
        hist_step1_ms < 120,
        "history step 1 duration {hist_step1_ms}ms unexpectedly high"
    );
    let mid_item = items
        .iter()
        .find(|item| item["text"] == "also note this")
        .unwrap();
    assert_eq!(mid_item["interjected"], true);
    let final_item = items
        .iter()
        .find(|item| item["text"] == "Compacted final reply")
        .unwrap();
    assert_eq!(final_item["trace"]["steps"][0]["step"], 2);
    assert_eq!(final_item["trace"]["steps"][0]["compacted"], true);

    // Turn 2: Cancel while Compactor is blocked between Step 1 and Step 2.
    // Step 1 must remain "done" and NOT emit a duplicate "interrupted" or "error" step_finished.
    gui.send("t2", "Cancel during compaction").await;
    assert_eq!(gui.event("step_started").await["turn"], "t2");
    assert_eq!(gui.event("tool_finished").await["turn"], "t2");
    compact_started.notified().await;
    let t2_end1 = gui.event("step_finished").await;
    assert_eq!(t2_end1["turn"], "t2");
    assert_eq!(t2_end1["step"], 1);
    assert_eq!(t2_end1["status"], "done");

    let stop = gui.result("stop", Some(json!({"turn": "t2"}))).await;
    assert_eq!(stop["stopped"], json!(["t2"]));
    let t2_done = gui.event("turn_finished").await;
    assert_eq!(t2_done["turn"], "t2");
    assert_eq!(t2_done["cancelled"], true);
    assert!(
        !gui.saved
            .iter()
            .any(|frame| frame["event"] == "step_finished" && frame["turn"] == "t2"),
        "Step 1 must not receive a duplicate step_finished on cancellation during compaction"
    );

    gui.close().await;
}

#[test]
fn only_one_desktop_can_lock_a_data_directory() {
    let temp = Temp::new();
    let first = lock(&temp.0).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            first.metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(
        lock(&temp.0)
            .unwrap_err()
            .to_string()
            .contains("Cortana desktop is already running")
    );
    assert!(lock(&temp.0.join("other")).is_ok());
    drop(first);
    assert!(lock(&temp.0).is_ok());
}

const BASE_CONFIG: &str = "[model]\nname = 'scripted'\n[sleep]\nidle_minutes = 0\n";
const REJECTED_TOKEN: &str = "123456:TEST-rejected";
const UNREACHABLE_TOKEN: &str = "123456:TEST-unreachable";
const NEXT_USER: i64 = 100000003;

fn telegram_config(api: &BotApi) -> String {
    format!(
        "{BASE_CONFIG}[telegram]\ntoken = '{TOKEN}'\nallowed_users = [{USER}]\napi_base = '{}'\n",
        api.base
    )
}

fn tg_update(update: i64, user: i64, text: &str) -> Value {
    json!({"update_id":update, "message": {
        "message_id": update, "chat": {"id": user, "type": "private"},
        "from": {"id": user}, "text": text,
    }})
}

fn telegram(channels: &Value) -> &Value {
    &channels["channels"][1]
}

impl Gui {
    async fn channel(&mut self, state: &str) -> Value {
        self.find(|frame| frame["event"] == "channel" && frame["state"] == state)
            .await
    }

    async fn channel_update(&mut self, revision: &Value, fields: Value) -> Value {
        let mut params = json!({"name":"telegram", "revision":revision});
        params
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        self.request("channel_update", Some(params)).await
    }
}

#[tokio::test]
async fn channel_updates_verify_credentials_and_change_the_allowlist_in_place() {
    let updates = Arc::new(AtomicBool::new(false));
    let enabled = updates.clone();
    let api = BotApi::start(move |call| {
        if call.method == "getMe" {
            match call.token.as_str() {
                REJECTED_TOKEN => return Some(BotReply {
                    status: "401 Unauthorized",
                    body: json!({"ok":false,"description":format!("credential {REJECTED_TOKEN} for {USER}")}),
                }),
                UNREACHABLE_TOKEN => return None,
                _ => (),
            }
        }
        if call.method == "getUpdates" && enabled.load(Ordering::SeqCst) && call.body["offset"] == 0 {
            return Some(BotReply::ok(json!([
                tg_update(1, USER, "denied now"),
                tg_update(2, NEXT_USER, "allowed now"),
            ])));
        }
        Some(BotReply::normal(call))
    }).await;

    let temp = Temp::new();
    let config = temp.0.join("config.toml");
    fs::write(
        &config,
        format!("{BASE_CONFIG}[telegram]\nenabled = false\n"),
    )
    .unwrap();
    let model = Script::new([Step::Reply("Allowed reply")]);
    let (mut gui, ready) = Gui::start(&temp, model.clone(), false).await;
    assert_eq!(ready["protocol"], 4);
    let before = gui.result("channels", None).await;
    assert_eq!(telegram(&before)["state"], "disabled");
    assert_eq!(telegram(&before)["settings"]["token_set"], false);
    assert_eq!(before["channels"][0]["fields"], json!([]));

    let enable = gui.channel_update(&before["revision"], json!({
        "enabled":true, "settings":{"token":TOKEN, "allowed_users":[USER], "api_base":api.base},
    })).await;
    assert_eq!(enable["result"]["channel"]["enabled"], true);
    assert!(!enable.to_string().contains(TOKEN));
    assert!(!fs::read_to_string(&config).unwrap().contains("enabled"));
    let starting = gui.channel("starting").await;
    assert_eq!(starting["settings"]["token_set"], true);
    let running = gui.channel("running").await;
    assert_eq!(running["identity"], "@ExampleBot");
    assert_eq!(running["holder"]["host"], "desktop");
    api.wait("getUpdates", |_| true).await;
    assert_eq!(api.matching("getMe", |call| call.token == TOKEN), 2);
    let connected = gui.result("channels", None).await;
    assert_eq!(*telegram(&connected), {
        let mut channel = running;
        channel.as_object_mut().unwrap().remove("event");
        channel
    });

    let changed = gui
        .channel_update(
            &connected["revision"],
            json!({"settings":{"allowed_users":[NEXT_USER]}}),
        )
        .await;
    let updated = &changed["result"];
    assert_eq!(
        updated["channel"]["settings"]["allowed_users"],
        json!([NEXT_USER])
    );
    assert_eq!(updated["channel"]["state"], "running");
    assert_eq!(updated["channel"]["since"], telegram(&connected)["since"]);
    updates.store(true, Ordering::SeqCst);
    api.wait("sendMessage", |call| {
        call.body["chat_id"] == NEXT_USER && call.body["text"] == "Allowed reply"
    })
    .await;
    api.wait("sendMessage", |call| {
        call.body["chat_id"] == USER
            && call.body["text"]
                .as_str()
                .unwrap()
                .contains("Not authorized")
    })
    .await;
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert_eq!(api.matching("getMe", |_| true), 2);

    let original = fs::read(&config).unwrap();
    for (token, code) in [
        (REJECTED_TOKEN, "token_rejected"),
        (UNREACHABLE_TOKEN, "verify_unreachable"),
    ] {
        let response = gui
            .channel_update(&updated["revision"], json!({"settings":{"token":token}}))
            .await;
        assert_eq!(response["code"], code);
        assert!(!response.to_string().contains(token));
        assert!(!response.to_string().contains(&USER.to_string()));
        assert_eq!(fs::read(&config).unwrap(), original);
    }
    let override_save = gui
        .channel_update(
            &updated["revision"],
            json!({
                "settings":{"token":UNREACHABLE_TOKEN}, "verify":false,
            }),
        )
        .await;
    assert_eq!(
        override_save["result"]["channel"]["settings"]["token_set"],
        true
    );
    assert!(!override_save.to_string().contains(UNREACHABLE_TOKEN));
    assert_eq!(gui.channel("stopping").await["holder"]["host"], "desktop");
    let retry = gui.channel("retrying").await;
    assert!(retry["retry_at"].is_u64());
    assert!(!retry.to_string().contains(UNREACHABLE_TOKEN));
    let disabled = gui
        .channel_update(
            &override_save["result"]["revision"],
            json!({"enabled":false}),
        )
        .await;
    assert_eq!(disabled["result"]["channel"]["state"], "disabled");
    assert!(
        fs::read_to_string(config)
            .unwrap()
            .contains("enabled = false")
    );
    assert!(!gui.server.outbox.accepts(&format!("telegram:{USER}")));
    assert!(
        gui.server
            .outbox
            .0
            .reach(&format!("telegram:{USER}"))
            .is_none()
    );
    assert!(gui.server.outbox.accepts(DESKTOP_TAPE));
    gui.close().await;
}

#[tokio::test]
async fn reload_reports_external_edits_and_revision_conflicts_and_keeps_a_valid_runtime() {
    let old = BotApi::start(|call| Some(BotReply::normal(call))).await;
    let new = BotApi::start(|call| Some(BotReply::normal(call))).await;
    let temp = Temp::new();
    let path = temp.0.join("config.toml");
    fs::write(&path, telegram_config(&old)).unwrap();
    let (mut gui, _) = Gui::start(&temp, Script::new([]), false).await;
    gui.channel("running").await;
    let before = gui.result("channels", None).await;
    fs::write(&path, telegram_config(&new)).unwrap();
    let pending = gui.result("channels", None).await;
    assert_ne!(pending["revision"], before["revision"]);
    assert_eq!(telegram(&pending)["pending_reload"], true);
    assert_eq!(telegram(&pending)["settings"]["api_base"], old.base);
    let rejected = gui
        .channel_update(
            &before["revision"],
            json!({"settings":{"token":REJECTED_TOKEN}}),
        )
        .await;
    assert_eq!(rejected["code"], "revision_conflict");
    assert_eq!(new.matching("getMe", |_| true), 0);

    fs::write(
        &path,
        format!("{BASE_CONFIG}[telegram\ntoken = '{TOKEN}'\n"),
    )
    .unwrap();
    let invalid = gui.result("channels", None).await;
    assert!(invalid["config_error"].is_string());
    assert!(!invalid.to_string().contains(TOKEN));
    assert_eq!(telegram(&invalid)["state"], "running");
    let failure = gui
        .request("channel_restart", Some(json!({"name":"telegram"})))
        .await;
    assert_eq!(failure["code"], "invalid");
    assert!(!failure.to_string().contains(TOKEN));
    assert!(gui.server.outbox.accepts(&format!("telegram:{USER}")));

    fs::write(&path, telegram_config(&new)).unwrap();
    let applied = gui
        .result("channel_restart", Some(json!({"name":"telegram"})))
        .await;
    assert_eq!(applied["channel"]["pending_reload"], false);
    assert_eq!(applied["channel"]["settings"]["api_base"], new.base);
    let running = gui.channel("running").await;
    assert_eq!(running["settings"]["api_base"], new.base);
    new.wait("getUpdates", |_| true).await;
    let invalid = gui
        .request("channel_restart", Some(json!({"name":"desktop"})))
        .await;
    assert_eq!(invalid["code"], "invalid");
    gui.close().await;
}

#[tokio::test]
async fn external_lease_holder_releases_to_desktop_without_running_the_same_task_twice() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let api = BotApi::start(move |call| {
        if call.method == "sendMessage" && count.fetch_add(1, Ordering::SeqCst) == 0 {
            return Some(BotReply {
                status: "500 Internal Server Error",
                body: json!({"ok":false}),
            });
        }
        Some(BotReply::normal(call))
    })
    .await;
    let temp = Temp::new();
    let path = temp.0.join("config.toml");
    fs::write(&path, telegram_config(&api)).unwrap();
    let config = Config::load(&path, true).unwrap();
    let model = Script::new([Step::Reply("Once")]);
    let owners = Arc::new(Owners::default());
    let app = Arc::new(
        App::new(
            model.clone(),
            Arc::new(ContinueTopic::default()),
            Arc::new(SqliteTapeStore::open(temp.0.join("transcripts.db")).unwrap()),
            Memory::open(temp.0.join("memory")).unwrap(),
            AppSettings {
                data_dir: config.data_dir.clone(),
                context_tokens: 64_000,
                compact_model: model.clone(),
                compact_timeout: config.compact.timeout,
                max_steps: config.max_steps,
                persona: "Offline CLI".into(),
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
                file_delivery: None,
                files: None,
                shell: None,
                mcp: None,
                skills: Skills::open(
                    SkillsConfig {
                        dir: temp.0.join("skills"),
                        records: temp.0.join("skills.json"),
                        git: "git".into(),
                    },
                    model.clone(),
                )
                .unwrap(),
                home: Some(temp.0.clone()),
                ask: Some(owners.clone()),
            },
        )
        .unwrap(),
    );
    let (stop_scheduler, scheduler_stopped) = oneshot::channel();
    let scheduler = tokio::spawn(app.live.clone().run_until(
        app.agent.clone(),
        Arc::new(RouterOutbox(owners.clone())),
        async {
            let _ = scheduler_stopped.await;
        },
    ));
    let cli = Channels::new(
        app.clone(),
        owners,
        Host::Cli,
        config.data_dir,
        path,
        config.telegram,
    )
    .with_processes(no_processes);
    let (stop_cli, cli_stopped) = oneshot::channel();
    let running = tokio::spawn(async move {
        cli.run_cli(async {
            let _ = cli_stopped.await;
        })
        .await
    });
    api.wait("getUpdates", |_| true).await;

    let gui_model = Script::new([]);
    let (mut gui, _) = Gui::start(&temp, gui_model.clone(), false).await;
    let external = gui.channel("external").await;
    assert_eq!(external["holder"]["host"], "cli");
    assert_eq!(external["holder"]["pid"], std::process::id());
    assert_eq!(api.matching("getMe", |_| true), 1);
    assert!(!gui.server.outbox.accepts(&format!("telegram:{USER}")));

    schedule_telegram_task(&app, json!({"prompt":"Execute only once"})).await;
    api.wait("sendMessage", |call| call.body["text"] == "[Task #1] Once")
        .await;
    time::timeout(Duration::from_secs(3), async {
        loop {
            let tasks = gui.result("tasks", None).await;
            if tasks["tasks"][0]["pending_delivery"] == true {
                assert_eq!(tasks["tasks"][0]["cancellable"], false);
                break;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    stop_cli.send(()).unwrap();
    running.await.unwrap().unwrap();
    stop_scheduler.send(()).unwrap();
    scheduler.await.unwrap();

    let active = gui.channel("running").await;
    assert_eq!(active["holder"]["host"], "desktop");
    assert!(gui.server.outbox.accepts(&format!("telegram:{USER}")));
    time::timeout(Duration::from_secs(3), async {
        while !gui.result("tasks", None).await["tasks"]
            .as_array()
            .unwrap()
            .is_empty()
        {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let origin = gui
        .server
        .app
        .agent
        .tape(format!("telegram:{USER}"))
        .entries()
        .await
        .unwrap();
    let origin_messages: Vec<_> = origin
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::Message(_)))
        .collect();
    assert_eq!(origin_messages.len(), 1);
    let sent_events: Vec<_> = origin
        .iter()
        .filter(|entry| {
            matches!(&entry.kind, EntryKind::Event { name, data }
                if name == "telegram_sent" && data["entry_id"] == origin_messages[0].id)
        })
        .collect();
    assert_eq!(sent_events.len(), 1);
    let entries = gui
        .server
        .app
        .agent
        .tape("cortana:task:1")
        .entries()
        .await
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(&entry.kind, EntryKind::Anchor { name, .. } if name == "task"))
            .count(),
        1
    );
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert!(gui_model.requests.lock().unwrap().is_empty());
    assert_eq!(
        api.matching("sendMessage", |call| call.body["text"]
            .as_str()
            .is_some_and(|text| text.ends_with("[Task #1] Once"))),
        2
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    schedule_telegram_task(
        &gui.server.app,
        json!({"prompt":"Cancel this task", "delay_minutes":10}),
    )
    .await;
    let tasks = gui.result("tasks", None).await;
    assert_eq!(tasks["tasks"][0]["cancellable"], true);
    assert_eq!(
        gui.result("task_cancel", Some(json!({"id":2}))).await["cancelled"],
        true
    );
    gui.close().await;
}

async fn schedule_telegram_task(app: &App, arguments: Value) {
    let run = RunContext {
        run_id: "fixture".into(),
        tape: app.agent.tape(format!("telegram:{USER}")),
        step: 1,
        state: Arc::default(),
    };
    let tool = app
        .live
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == "task_create")
        .unwrap();
    tool.call(
        &ToolContext {
            run,
            call: call("task_create", arguments.clone()),
        },
        arguments,
    )
    .await
    .unwrap();
}

static LEGACY_PRESENT: AtomicBool = AtomicBool::new(false);

fn legacy_fixture() -> io::Result<String> {
    if LEGACY_PRESENT.load(Ordering::SeqCst) {
        return Ok(format!(
            " {} /tmp/old/cortana --config config.toml telegram\n",
            std::process::id() + 1
        ));
    }
    Ok(String::new())
}

#[tokio::test]
async fn desktop_waits_for_a_legacy_poller_and_takes_its_place() {
    let api = BotApi::start(|call| Some(BotReply::normal(call))).await;
    let temp = Temp::new();
    fs::write(temp.0.join("config.toml"), telegram_config(&api)).unwrap();
    LEGACY_PRESENT.store(true, Ordering::SeqCst);
    let (mut gui, _) =
        Gui::start_with(&temp, Script::new([]), false, legacy_fixture, pending()).await;
    let external = gui.channel("external").await;
    assert_eq!(
        external["holder"],
        json!({"pid":std::process::id() + 1, "host":"legacy", "started_at":null})
    );
    let lock = OpenOptions::new()
        .write(true)
        .open(temp.0.join(if cfg!(windows) {
            "telegram.lock.guard"
        } else {
            "telegram.lock"
        }))
        .unwrap();
    lock.try_lock().unwrap();
    drop(lock);
    assert_eq!(api.matching("getMe", |_| true), 0);
    LEGACY_PRESENT.store(false, Ordering::SeqCst);
    gui.channel("running").await;
    api.wait("getUpdates", |_| true).await;
    gui.close().await;
}

#[tokio::test]
async fn sustained_poll_conflicts_release_the_lease_until_explicit_retry() {
    let conflict = Arc::new(AtomicBool::new(true));
    let mode = conflict.clone();
    let api = BotApi::start(move |call| {
        Some(if call.method == "getUpdates" && mode.load(Ordering::SeqCst) {
            BotReply { status: "409 Conflict", body: json!({"ok":false,
                "description":format!("terminated by other getUpdates request {TOKEN} {USER}"),
            }) }
        } else {
            BotReply::normal(call)
        })
    }).await;
    let temp = Temp::new();
    fs::write(temp.0.join("config.toml"), telegram_config(&api)).unwrap();
    let (mut gui, _) = Gui::start(&temp, Script::new([]), false).await;
    gui.channel("running").await;
    let retry = gui.channel("retrying").await;
    let tape = format!("telegram:{USER}");
    assert!(!gui.server.outbox.accepts(&tape));
    assert!(gui.server.outbox.0.reach(&tape).is_none());
    assert!(retry["detail"].as_str().unwrap().contains("409"));
    let final_state = gui.channel("conflict").await;
    assert_eq!(final_state["holder"], Value::Null);
    assert_eq!(final_state["retry_at"], Value::Null);
    assert_eq!(api.matching("getUpdates", |_| true), 3);
    assert!(!final_state["recent"].to_string().contains(TOKEN));
    assert!(
        !final_state["recent"]
            .to_string()
            .contains(&USER.to_string())
    );
    let lock = OpenOptions::new()
        .write(true)
        .open(temp.0.join(if cfg!(windows) {
            "telegram.lock.guard"
        } else {
            "telegram.lock"
        }))
        .unwrap();
    lock.try_lock().unwrap();
    drop(lock);

    conflict.store(false, Ordering::SeqCst);
    gui.result("channel_restart", Some(json!({"name":"telegram"})))
        .await;
    let recovered = gui.channel("running").await;
    assert_eq!(recovered["identity"], "@ExampleBot");
    assert!(gui.server.outbox.accepts(&tape));
    gui.close().await;
}

#[tokio::test]
async fn shutdown_signal_drains_active_messages_before_releasing_the_lease() {
    let pending = Arc::new(AtomicUsize::new(0));
    let polled = pending.clone();
    let api = BotApi::start(move |call| {
        Some(
            if call.method == "getUpdates" && polled.fetch_add(1, Ordering::SeqCst) == 0 {
                BotReply::ok(json!([tg_update(1, USER, "active work")]))
            } else {
                BotReply::normal(call)
            },
        )
    })
    .await;
    let temp = Temp::new();
    fs::write(temp.0.join("config.toml"), telegram_config(&api)).unwrap();
    let release = Arc::new(Notify::new());
    let model = Script::new([
        Step::Wait(release.clone(), vec![call("unknown_tool", json!({}))]),
        Step::Reply("Graceful reply"),
    ]);
    let (shutdown, stopping) = oneshot::channel();
    let (mut gui, _) = Gui::start_with(&temp, model.clone(), false, no_processes, async {
        let _ = stopping.await;
    })
    .await;
    gui.channel("running").await;
    time::timeout(Duration::from_secs(3), async {
        while model.requests.lock().unwrap().is_empty() {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let clock = time::Instant::now();
    shutdown.send(()).unwrap();
    gui.channel("stopping").await;
    assert!(!gui.server.outbox.accepts(&format!("telegram:{USER}")));
    let lock = OpenOptions::new()
        .write(true)
        .open(temp.0.join(if cfg!(windows) {
            "telegram.lock.guard"
        } else {
            "telegram.lock"
        }))
        .unwrap();
    assert!(matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));
    release.notify_one();
    api.wait("sendMessage", |call| call.body["text"] == "Graceful reply")
        .await;
    time::timeout(Duration::from_secs(12), &mut gui.running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(clock.elapsed() < Duration::from_secs(12));
    lock.try_lock().unwrap();
}

#[tokio::test]
async fn webhook_failure_waits_for_a_config_change_and_never_removes_the_webhook() {
    let webhook = Arc::new(AtomicBool::new(true));
    let active = webhook.clone();
    let api = BotApi::start(move |call| {
        Some(if call.method == "getUpdates" && active.load(Ordering::SeqCst) {
            BotReply { status:"409 Conflict", body:json!({
                "ok":false, "description":"can't use getUpdates method while webhook is active",
            }) }
        } else {
            BotReply::normal(call)
        })
    }).await;
    let temp = Temp::new();
    fs::write(temp.0.join("config.toml"), telegram_config(&api)).unwrap();
    let (mut gui, _) = Gui::start(&temp, Script::new([]), false).await;
    let failed = gui.channel("failed").await;
    assert!(
        failed["detail"]
            .as_str()
            .unwrap()
            .contains("active webhook")
    );
    assert_eq!(failed["holder"], Value::Null);
    assert_eq!(failed["retry_at"], Value::Null);
    assert_eq!(api.matching("getUpdates", |_| true), 1);
    assert_eq!(api.matching("deleteWebhook", |_| true), 0);

    webhook.store(false, Ordering::SeqCst);
    let current = gui.result("channels", None).await;
    let response = gui
        .channel_update(
            &current["revision"],
            json!({"settings":{"allowed_users":[NEXT_USER]}}),
        )
        .await;
    assert_eq!(
        response["result"]["channel"]["settings"]["allowed_users"],
        json!([NEXT_USER])
    );
    gui.find(|frame| {
        frame["event"] == "channel"
            && frame["state"] == "running"
            && frame["settings"]["allowed_users"] == json!([NEXT_USER])
    })
    .await;
    gui.close().await;
}

#[tokio::test]
async fn desktop_routes_only_confirmed_supplements_into_the_running_turn() {
    for (incoming, expected_topic) in [
        ("Use staging for the migration", 2),
        ("Check the saved invoice total", 1),
        ("subject dinner", 3),
        ("Send an update with the judge offline", 3),
        ("Send an update with an invalid judgment", 3),
    ] {
        let temp = Temp::new();
        let release = Arc::new(Notify::new());
        let interjected = expected_topic == 2;
        let mut steps = vec![Step::Wait(
            release.clone(),
            vec![call("missing_offline_tool", json!({}))],
        )];
        if !interjected {
            steps.push(Step::Reply("Separate answer"));
        }
        steps.push(Step::Reply("Migration done"));
        let model = Script::new(steps);
        let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
        let invoice = gui
            .server
            .app
            .topics
            .route(DESKTOP_TAPE, "old", "Record the invoice", RouteHint::New)
            .await
            .unwrap();
        let tape = gui.server.app.agent.tape(invoice.tape.as_str());
        for message in [
            Message::User("Record the invoice".into()),
            Message::Assistant(AssistantMessage {
                content: "Invoice saved".into(),
                ..Default::default()
            }),
        ] {
            tape.append(EntryKind::Message(message), Value::Null)
                .await
                .unwrap();
        }

        gui.send("active", "subject migration").await;
        assert_eq!(gui.event("reasoning").await["turn"], "active");
        gui.send("incoming", incoming).await;
        if interjected {
            let event = gui.event("interjected").await;
            assert_eq!(event["turn"], "active");
            assert_eq!(event["message_id"], "incoming");
        } else {
            gui.find(|frame| frame["event"] == "turn_started" && frame["turn"] == "incoming")
                .await;
            let finished = gui
                .find(|frame| frame["event"] == "turn_finished" && frame["turn"] == "incoming")
                .await;
            assert_eq!(finished["text"], "Separate answer");
            assert_eq!(gui.result("state", None).await["turns"], json!(["active"]));
        }
        let routed = gui
            .server
            .app
            .topics
            .lookup_routed_message(DESKTOP_TAPE, "incoming")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(routed.topic_id, expected_topic, "{incoming}");
        release.notify_one();
        let finished = gui
            .find(|frame| frame["event"] == "turn_finished" && frame["turn"] == "active")
            .await;
        assert_eq!(finished["text"], "Migration done");
        assert!(
            !gui.saved
                .iter()
                .any(|frame| frame["event"] == "interjected")
        );
        {
            let requests = model.requests.lock().unwrap();
            let migration = requests.last().unwrap();
            let framed = Message::User(format!("{INTERJECTION_FRAME}{incoming}"));
            assert_eq!(migration.messages.contains(&framed), interjected);
            if interjected {
                assert_eq!(requests.len(), 2);
                assert_eq!(migration.messages.last(), Some(&framed));
            } else {
                assert_eq!(requests.len(), 3);
                let separate = &requests[1].messages;
                assert_eq!(separate.last(), Some(&Message::User(incoming.into())));
                assert_eq!(
                    separate.contains(&Message::User("Record the invoice".into())),
                    expected_topic == 1
                );
                assert!(!migration.messages.contains(&Message::User(incoming.into())));
            }
        }
        gui.close().await;
    }
}

#[tokio::test]
async fn desktop_runs_four_topics_and_merges_messages_queued_during_dreaming() {
    let temp = Temp::new();
    let release = Arc::new(Notify::new());
    let finish_dream = Arc::new(Notify::new());
    let model = Script::new([
        Step::Stream(release.clone(), "stream A"),
        Step::Stream(release.clone(), "stream B"),
        Step::Stream(release.clone(), "stream C"),
        Step::Stream(release.clone(), "stream D"),
        Step::Stream(finish_dream.clone(), "Dream finished"),
        Step::Reply("combined answer"),
    ]);
    let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
    for id in ["a", "b", "c", "d"] {
        gui.send(id, &format!("subject {id}")).await;
        assert_eq!(
            gui.event("turn_started").await,
            json!({"event":"turn_started", "turn":id})
        );
        let delta = gui
            .find(|frame| frame["event"] == "text" && frame["turn"] == id)
            .await;
        assert!(delta["delta"].as_str().unwrap().starts_with("stream "));
        assert_eq!(delta["step"], 1);
        let step = gui
            .find(|frame| frame["event"] == "step_started" && frame["turn"] == id)
            .await;
        assert_eq!(step["step"], 1);
    }
    let state = gui.result("state", None).await;
    assert_eq!(state["turns"], json!(["a", "b", "c", "d"]));
    assert_eq!(state["queued"], 0);
    assert_eq!(
        gui.result("stop", Some(json!({"turn":"a"}))).await,
        json!({"stopped":["a"]})
    );
    assert_eq!(
        gui.result("state", None).await["turns"],
        json!(["b", "c", "d"])
    );
    release.notify_waiters();
    for id in ["b", "c", "d"] {
        let finished = gui
            .find(|frame| frame["event"] == "turn_finished" && frame["turn"] == id)
            .await;
        assert_eq!(finished["cancelled"], false);
    }
    time::timeout(
        Duration::from_secs(5),
        gui.server.app.hub.wait_idle(DESKTOP_TAPE),
    )
    .await
    .unwrap();

    gui.send("dream", "/dream").await;
    let dreaming = gui
        .find(|frame| frame["event"] == "activity" && frame["sleeping"] == true)
        .await;
    assert_eq!(dreaming["turns"], json!(["dream"]));
    gui.send("waiting", "subject waiting").await;
    gui.send("first-follow-up", "first follow-up").await;
    gui.send("second-follow-up", "second follow-up").await;
    gui.send("skip", "cancel before start").await;
    let state = gui.result("state", None).await;
    assert_eq!(state["turns"], json!(["dream"]));
    assert_eq!(state["queued"], 4);
    assert!(matches!(
        gui.judge.requests.lock().unwrap().last().unwrap().messages.as_slice(),
        [Message::User(excerpt)] if excerpt.contains("State: queued\nQueued prompt: subject waiting\nQueued prompt: first follow-up\nQueued prompt: second follow-up\n")
    ));
    assert_eq!(
        gui.result("stop", Some(json!({"turn":"skip"}))).await,
        json!({"stopped":["skip"]})
    );
    let skipped = gui
        .find(|frame| frame["event"] == "turn_finished" && frame["turn"] == "skip")
        .await;
    assert_eq!(skipped["cancelled"], true);
    assert_eq!(gui.result("state", None).await["queued"], 3);
    assert!(
        gui.server
            .app
            .agent
            .tape("desktop~t6")
            .entries()
            .await
            .unwrap()
            .is_empty()
    );
    finish_dream.notify_one();
    let dream = gui
        .find(|frame| frame["event"] == "turn_finished" && frame["turn"] == "dream")
        .await;
    assert!(dream["text"].as_str().unwrap().ends_with("Dream finished"));
    for id in ["first-follow-up", "second-follow-up"] {
        assert_eq!(
            gui.event("interjected").await,
            json!({"event":"interjected", "turn":"waiting", "message_id":id})
        );
    }
    let finished = gui
        .find(|frame| frame["event"] == "turn_finished" && frame["turn"] == "waiting")
        .await;
    assert_eq!(finished["text"], "combined answer");
    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 6);
        assert_eq!(
            requests[5].messages,
            [
                Message::User("subject waiting".into()),
                Message::User(format!("{INTERJECTION_FRAME}first follow-up")),
                Message::User(format!("{INTERJECTION_FRAME}second follow-up")),
            ]
        );
    }
    assert!(
        gui.saved
            .iter()
            .all(|frame| frame["turn"] != "skip" || frame["event"] != "turn_started")
    );
    let state = gui.result("state", None).await;
    assert_eq!(state["turns"], json!([]));
    assert_eq!(state["queued"], 0);
    gui.close().await;
}

#[tokio::test]
async fn desktop_stop_all_clears_every_running_and_waiting_reply() {
    let temp = Temp::new();
    let model = Script::new(
        ["stream A", "stream B", "stream C", "stream D"]
            .map(|text| Step::Stream(Arc::new(Notify::new()), text)),
    );
    let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
    for id in ["a", "b", "c", "d"] {
        gui.send(id, &format!("subject {id}")).await;
        gui.find(|frame| frame["event"] == "text" && frame["turn"] == id)
            .await;
    }
    gui.send("command", "/start").await;
    gui.send("follow", "follow-up").await;
    let state = gui.result("state", None).await;
    assert_eq!(state["turns"], json!(["a", "b", "c", "d"]));
    assert_eq!(state["queued"], 2);
    assert_eq!(
        gui.result("stop", None).await,
        json!({"stopped":["a","b","c","command","d","follow"]})
    );
    for id in ["a", "b", "c", "d", "command", "follow"] {
        let event = gui
            .find(|frame| frame["event"] == "turn_finished" && frame["turn"] == id)
            .await;
        assert_eq!(event["cancelled"], true);
    }
    let state = gui.result("state", None).await;
    assert_eq!(state["turns"], json!([]));
    assert_eq!(state["queued"], 0);
    assert!(gui.saved.iter().all(|frame| {
        frame["event"] != "turn_started"
            || (frame["turn"] != "command" && frame["turn"] != "follow")
    }));
    assert_eq!(model.requests.lock().unwrap().len(), 4);
    gui.close().await;
}

#[tokio::test]
async fn desktop_history_keeps_both_interjection_frames_inside_the_turn() {
    let temp = Temp::new();
    let (mut gui, _) = Gui::start(&temp, Script::new([]), false).await;
    let tape = gui.server.app.agent.tape(DESKTOP_TAPE);
    let meta = json!({"run_id": "past-run"});
    for message in [
        Message::User("Start work".into()),
        Message::Assistant(AssistantMessage {
            content: "Checking".into(),
            tool_calls: vec![call("offline_tool", json!({}))],
            ..Default::default()
        }),
        Message::Tool(cortana_core::ToolResult {
            call_id: "call-offline_tool".into(),
            name: "offline_tool".into(),
            content: "Done".into(),
            is_error: false,
            images: Vec::new(),
        }),
        Message::User(format!("{LEGACY_INTERJECTION_FRAME}First correction")),
        Message::User(format!("{INTERJECTION_FRAME}Second correction")),
        Message::Assistant(AssistantMessage {
            content: "Final answer".into(),
            ..Default::default()
        }),
    ] {
        tape.append(EntryKind::Message(message), meta.clone())
            .await
            .unwrap();
    }
    tape.event("run", json!({"run_id":"past-run", "status":"ok"}))
        .await
        .unwrap();

    let history = gui.result("history", None).await;
    let items = history["items"].as_array().unwrap();
    let messages: Vec<_> = items
        .iter()
        .map(|item| item["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        messages,
        [
            "Start work",
            "",
            "First correction",
            "Second correction",
            "Final answer"
        ]
    );
    assert_eq!(items[1]["source"], "progress");
    assert_eq!(items[1]["replyable"], false);
    let pre_steps = items[1]["trace"]["steps"].as_array().unwrap();
    assert_eq!(pre_steps.len(), 1);
    assert_eq!(pre_steps[0]["step"], 1);
    assert_eq!(pre_steps[0]["note"], "Checking");
    assert_eq!(pre_steps[0]["tools"][0]["status"], "done");
    assert_eq!(items[2]["interjected"], true);
    assert_eq!(items[3]["interjected"], true);
    let post_steps = items[4]["trace"]["steps"].as_array().unwrap();
    assert_eq!(post_steps.len(), 1);
    assert_eq!(post_steps[0]["step"], 2);
    gui.close().await;
}

#[tokio::test]
async fn desktop_history_pages_use_global_ids_and_keep_tool_results_on_their_tape() {
    use cortana_core::ToolResult;

    let temp = Temp::new();
    let (mut gui, _) = Gui::start(&temp, Script::new([]), false).await;
    let app = &gui.server.app;
    for (id, label) in [("a", "alpha"), ("b", "beta")] {
        app.topics
            .route(DESKTOP_TAPE, id, label, RouteHint::New)
            .await
            .unwrap();
    }
    let a = app.agent.tape(DESKTOP_TAPE);
    let b = app.agent.tape("desktop~t2");
    for (tape, tool) in [(&a, "alpha"), (&b, "beta")] {
        tape.append(
            EntryKind::Message(Message::User(format!("Owner {tool}"))),
            Value::Null,
        )
        .await
        .unwrap();
        tape.append(
            EntryKind::Message(Message::Assistant(AssistantMessage {
                tool_calls: vec![ToolCall {
                    id: "same-call".into(),
                    name: tool.into(),
                    arguments: json!({}),
                }],
                ..Default::default()
            })),
            Value::Null,
        )
        .await
        .unwrap();
    }
    for (tape, tool, is_error) in [(&b, "beta", true), (&a, "alpha", false)] {
        tape.append(
            EntryKind::Message(Message::Tool(ToolResult {
                call_id: "same-call".into(),
                name: tool.into(),
                content: "result".into(),
                is_error,
                images: Vec::new(),
            })),
            Value::Null,
        )
        .await
        .unwrap();
        tape.append(
            EntryKind::Message(Message::Assistant(AssistantMessage {
                content: format!("Reply {tool}"),
                ..Default::default()
            })),
            Value::Null,
        )
        .await
        .unwrap();
    }
    let recent = gui.result("history", Some(json!({"limit":2}))).await;
    let items = recent["items"].as_array().unwrap();
    assert_eq!(items[0]["text"], "Reply beta");
    assert!(items[0].get("topic").is_none());
    assert_eq!(items[0]["tools"], json!([{"name":"beta","is_error":true}]));
    assert_eq!(items[1]["text"], "Reply alpha");
    assert_eq!(
        items[1]["tools"],
        json!([{"name":"alpha","is_error":false}])
    );
    assert!(items[0]["id"].as_u64().unwrap() < items[1]["id"].as_u64().unwrap());
    assert_eq!(recent["more"], true);
    let prior = gui
        .result("history", Some(json!({"before":items[0]["id"],"limit":2})))
        .await;
    assert_eq!(prior["items"][0]["text"], "Owner alpha");
    assert_eq!(prior["items"][1]["text"], "Owner beta");
    assert_eq!(prior["more"], false);
    gui.close().await;
}

struct TopicTaskModel(Arc<Notify>);

#[async_trait]
impl Model for TopicTaskModel {
    async fn complete(
        &self,
        request: &LlmRequest,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let input = request
            .messages
            .iter()
            .find_map(|message| match message {
                Message::User(text) => Some(text.as_str()),
                _ => None,
            })
            .unwrap();
        let tool_done = request
            .messages
            .iter()
            .any(|message| matches!(message, Message::Tool(_)));
        let mut message = AssistantMessage::default();
        match input {
            "Hold topic one" => {
                on_delta(Delta::Reasoning("holding".into()));
                self.0.notified().await;
                message.content = "Topic one complete".into();
            }
            "Schedule a check" if !tool_done => {
                message.tool_calls = vec![call("task_create", json!({"prompt":"Offline check"}))];
            }
            "Schedule a check" => message.content = "Scheduled".into(),
            text if text.starts_with("[Scheduled task #") && !tool_done => {
                message.tool_calls = vec![call("shell", json!({"command":"printf 'offline'"}))];
            }
            text if text.starts_with("[Scheduled task #") => message.content = "Checked".into(),
            _ => panic!("unexpected input {input}"),
        }
        Ok(LlmResponse {
            message,
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn desktop_task_preserves_internal_delivery_and_shows_its_task_id() {
    let temp = Temp::new();
    let release = Arc::new(Notify::new());
    let (mut gui, _) = Gui::start(&temp, Arc::new(TopicTaskModel(release.clone())), true).await;
    gui.send("hold", "Hold topic one").await;
    gui.event("reasoning").await;
    gui.send("schedule", "Schedule a check").await;
    let prompt = gui.event("prompt").await;
    assert_eq!(prompt["source"], json!({"task":1}));
    assert!(prompt["html"].as_str().unwrap().contains("来源：后台任务"));
    assert!(!prompt["html"].as_str().unwrap().contains("话题："));
    let tasks = gui.result("tasks", None).await;
    for field in ["topic", "topic_title", "thread"] {
        assert!(tasks["tasks"][0].get(field).is_none());
    }
    assert_eq!(tasks["tasks"][0]["origin"], DESKTOP_TAPE);
    gui.result(
        "answer",
        Some(json!({"prompt_id":prompt["prompt_id"],"button":"allow"})),
    )
    .await;
    let message = gui.event("message").await;
    assert!(message.get("topic").is_none());
    assert_eq!(message["task"], 1);
    assert_eq!(message["text"], "[Task #1] Checked");
    assert_eq!(gui.result("state", None).await["turns"], json!(["hold"]));
    let history = gui.result("history", None).await;
    let stored = gui
        .server
        .app
        .agent
        .tape("desktop~t2")
        .entries()
        .await
        .unwrap();
    assert!(stored.iter().any(|entry| entry.meta["source"] == "task"));
    assert_eq!(
        history["items"].as_array().unwrap().last().unwrap()["source"],
        "task"
    );
    release.notify_one();
    gui.find(|frame| frame["event"] == "turn_finished" && frame["turn"] == "hold")
        .await;
    gui.close().await;
}

#[tokio::test]
async fn desktop_mcp_status_and_command_merge_and_sort_mounts() {
    let temp = Temp::new();
    fs::write(
        temp.0.join("config.toml"),
        r#"
[model]
name = "scripted"
[sleep]
idle_minutes = 0
[mcp.servers.local]
command = "unused-test-command"
mount = true
"#,
    )
    .unwrap();
    let shape = json!(["stdio", "unused-test-command", []]).to_string();
    let hash = shape.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    let tools = ["lookup", "recent", "read", "other"]
        .map(|name| json!({"name":name, "inputSchema":{"type":"object"}}));
    fs::write(
        temp.0.join("mcp-catalog.json"),
        json!({"version":1,"servers":{"local":{
            "config_hash":format!("{hash:016x}"), "fetched_at":now(), "has_resources":false,
            "tools":tools,
        }}})
        .to_string(),
    )
    .unwrap();
    let (mut gui, _) = Gui::start(&temp, Script::new([]), false).await;
    for (id, input) in [("one", "First"), ("two", "Second")] {
        gui.server
            .app
            .topics
            .route(DESKTOP_TAPE, id, input, RouteHint::New)
            .await
            .unwrap();
    }
    for (tape, name) in [
        ("desktop", "recent"),
        ("desktop", "lookup"),
        ("desktop~t2", "read"),
        ("desktop~t2", "lookup"),
        ("cli", "other"),
    ] {
        gui.server
            .app
            .agent
            .tape(tape)
            .event("mcp_mount", json!({"tool":format!("local__{name}")}))
            .await
            .unwrap();
    }
    let status = gui.result("mcp_status", None).await;
    assert_eq!(
        status["mounted"],
        json!(["local__lookup", "local__read", "local__recent"])
    );
    gui.send("mcp", "/mcp").await;
    let done = gui.event("turn_finished").await;
    assert!(
        done["text"]
            .as_str()
            .unwrap()
            .contains("当前已加载：local__lookup、local__read、local__recent")
    );
    gui.close().await;
}

#[tokio::test]
async fn telegram_shutdown_cancels_topic_workers_after_the_ten_second_grace() {
    let api = BotApi::start(|call| {
        Some(if call.method == "getUpdates" && call.body["offset"] == 0 {
            BotReply::ok(json!([tg_update(1, USER, "held Telegram turn")]))
        } else {
            BotReply::normal(call)
        })
    })
    .await;
    let temp = Temp::new();
    fs::write(temp.0.join("config.toml"), telegram_config(&api)).unwrap();
    let model = Script::new([Step::Wait(Arc::new(Notify::new()), Vec::new())]);
    let (shutdown, stopping) = oneshot::channel();
    let (mut gui, _) = Gui::start_with(&temp, model.clone(), false, no_processes, async {
        let _ = stopping.await;
    })
    .await;
    let origin = format!("telegram:{USER}");
    time::timeout(Duration::from_secs(5), async {
        while model.requests.lock().unwrap().is_empty() {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let start = time::Instant::now();
    shutdown.send(()).unwrap();
    gui.channel("stopping").await;
    time::timeout(Duration::from_secs(12), &mut gui.running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(start.elapsed() >= Duration::from_secs(10));
    assert_eq!(
        gui.server.app.hub.activity(&gui.server.app, &origin)["turns"],
        json!([])
    );
    assert_eq!(
        api.matching("setMessageReaction", |call| call.body["reaction"]
            == json!([])),
        1
    );
    assert_eq!(api.matching("sendMessage", |_| true), 0);
}

#[tokio::test]
async fn task_progress_streams_steps_approvals_snapshots_and_task_trace_without_topic_leaks() {
    let temp = Temp::new();
    let created = now();
    fs::write(
        temp.0.join("tasks.json"),
        json!({
            "next_id": 2,
            "tasks": [{
                "id": 1,
                "origin": "desktop",
                "thread": "desktop~t7",
                "prompt": "Check workspace and run command",
                "created": created,
                "start": "now",
                "next": created,
                "every_minutes": null
            }]
        })
        .to_string(),
    )
    .unwrap();
    let release_step2 = Arc::new(Notify::new());
    let script = Script::new([
        Step::Calls(vec![call("shell", json!({"command": "echo ok"}))]),
        Step::Stream(release_step2.clone(), "All checks passed"),
    ]);
    let (mut gui, _) = Gui::start(&temp, script, true).await;

    // Wait for blocking shell approval prompt (ApprovalMode::Ask) to open on Desktop.
    let prompt = gui.event("prompt").await;
    let mid_tasks = gui.result("tasks", None).await;
    assert!(mid_tasks["seq"].as_u64().is_some_and(|seq| seq > 0));
    let task = &mid_tasks["tasks"][0];
    assert_eq!(task["id"], 1);
    assert_eq!(task["running"], true);
    assert_eq!(task["has_history"], true);
    assert_eq!(task["active_run"]["waiting_approval"], true);
    assert_eq!(task["active_run"]["pending_approvals"], 0);
    for forbidden in ["thread", "topic", "topic_title"] {
        assert!(task.get(forbidden).is_none());
        assert!(task["active_run"].get(forbidden).is_none());
    }
    let live_steps = task["active_run"]["steps"].as_array().unwrap();
    assert!(!live_steps.is_empty());
    assert_eq!(live_steps[0]["tools"][0]["name"], "shell");

    // Approve blocking shell command and wait for waiting_approval to clear.
    gui.result(
        "answer",
        Some(json!({"prompt_id": prompt["prompt_id"], "button": "allow"})),
    )
    .await;
    let cleared = gui
        .find(|frame| {
            frame["event"] == "task_approval"
                && frame["task"] == 1
                && frame["waiting_approval"] == false
        })
        .await;
    assert_eq!(cleared["pending_approvals"], 0);
    release_step2.notify_one();

    let message = gui
        .find(|frame| frame["event"] == "message" && frame["kind"] == "task")
        .await;
    assert_eq!(message["task"], 1);
    let reply_id = message["task_reply_id"]
        .as_u64()
        .expect("live task message carries task_reply_id");

    let finished = gui
        .find(|frame| frame["event"] == "task_finished" && frame["task"] == 1)
        .await;
    assert_eq!(finished["outcome"], "completed");

    // Verify monotonic sequence numbers across all captured task events and zero topic/thread leaks.
    let task_events: Vec<&Value> = gui
        .saved
        .iter()
        .filter(|frame| {
            frame["event"]
                .as_str()
                .is_some_and(|name| name.starts_with("task_"))
        })
        .collect();
    assert!(!task_events.is_empty());
    let mut prev_seq = 0;
    for event in &task_events {
        let seq = event["seq"].as_u64().expect("task event carries seq");
        assert!(seq > prev_seq, "non-monotonic seq {seq} <= {prev_seq}");
        prev_seq = seq;
        for forbidden in ["thread", "topic", "topic_title"] {
            assert!(
                event.get(forbidden).is_none(),
                "leaked {forbidden}: {event}"
            );
        }
    }

    // Reconstruct persisted task trace by exact reply_id.
    let trace_res = gui
        .result("task_trace", Some(json!({"id": 1, "reply_id": reply_id})))
        .await;
    let trace = &trace_res["trace"];
    assert_eq!(trace["status"], "ok");
    assert_eq!(trace["reply_id"], reply_id);
    assert!(trace["steps"].as_array().unwrap().len() >= 2);
    assert_eq!(trace["steps"][0]["tools"][0]["name"], "shell");
    for forbidden in ["thread", "topic", "topic_title"] {
        assert!(trace.get(forbidden).is_none());
    }

    // Also verify desktop history exposes task + task_reply_id on the delivered task message.
    let history = gui.result("history", None).await;
    let task_item = history["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["source"] == "task")
        .expect("task history item");
    assert_eq!(task_item["task"], 1);
    assert_eq!(task_item["task_reply_id"], reply_id);

    gui.close().await;
}

#[tokio::test]
async fn deferred_task_approval_and_concurrent_tasks_do_not_cross_steps() {
    struct ConcurrentTasksModel {
        alpha_step: AtomicUsize,
        beta_step: AtomicUsize,
        release_alpha: Arc<Notify>,
        release_beta: Arc<Notify>,
        beta_waiting: Arc<Notify>,
    }

    #[async_trait]
    impl Model for ConcurrentTasksModel {
        async fn complete(
            &self,
            request: &LlmRequest,
            on_delta: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let prompt = request
                .messages
                .iter()
                .filter_map(|msg| match msg {
                    Message::User(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            let mut message = AssistantMessage::default();
            if prompt.contains("Alpha task") {
                match self.alpha_step.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        message.tool_calls = vec![call(
                            "shell",
                            json!({"command": "printf done > alpha.marker"}),
                        )];
                    }
                    _ => {
                        on_delta(Delta::Text("Alpha running".into()));
                        self.release_alpha.notified().await;
                        message.content = "Alpha finished".into();
                    }
                }
            } else if prompt.contains("Beta task") {
                match self.beta_step.fetch_add(1, Ordering::SeqCst) {
                    0 => {
                        message.tool_calls = vec![call("list_tasks", json!({}))];
                    }
                    _ => {
                        on_delta(Delta::Text("Beta running".into()));
                        self.beta_waiting.notify_one();
                        self.release_beta.notified().await;
                        message.content = "Beta finished".into();
                    }
                }
            } else {
                message.content = "Unexpected prompt".into();
            }
            Ok(LlmResponse {
                message,
                usage: Usage {
                    input_tokens: 20,
                    output_tokens: 5,
                },
            })
        }
    }

    let temp = Temp::new();
    let created = now();
    fs::write(
        temp.0.join("tasks.json"),
        json!({
            "next_id": 3,
            "tasks": [
                {
                    "id": 1,
                    "origin": "desktop",
                    "thread": "desktop~t1",
                    "prompt": "Alpha task with deferred shell",
                    "created": created,
                    "start": "now",
                    "next": created,
                    "every_minutes": null
                },
                {
                    "id": 2,
                    "origin": "desktop",
                    "thread": "desktop~t2",
                    "prompt": "Beta task listing tasks",
                    "created": created,
                    "start": "now",
                    "next": created,
                    "every_minutes": null
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let release_alpha = Arc::new(Notify::new());
    let release_beta = Arc::new(Notify::new());
    let beta_waiting = Arc::new(Notify::new());
    let model = Arc::new(ConcurrentTasksModel {
        alpha_step: AtomicUsize::new(0),
        beta_step: AtomicUsize::new(0),
        release_alpha: release_alpha.clone(),
        release_beta: release_beta.clone(),
        beta_waiting: beta_waiting.clone(),
    });
    let (mut gui, _) = Gui::start_auto(&temp, model).await;

    // Wait for task #1 deferred approval prompt AND task #2 reaching its second step.
    let prompt = gui.event("prompt").await;
    time::timeout(Duration::from_secs(5), beta_waiting.notified())
        .await
        .unwrap();

    let snapshot = gui.result("tasks", None).await;
    let tasks = snapshot["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2);
    let alpha = tasks.iter().find(|t| t["id"] == 1).unwrap();
    let beta = tasks.iter().find(|t| t["id"] == 2).unwrap();

    // Deferred approval keeps waiting_approval=false while incrementing pending_approvals=1.
    assert_eq!(alpha["running"], true);
    assert_eq!(alpha["active_run"]["waiting_approval"], false);
    assert_eq!(alpha["active_run"]["pending_approvals"], 1);
    assert_eq!(alpha["active_run"]["steps"][0]["tools"][0]["name"], "shell");

    // Task #2 runs concurrently with its own isolated steps and zero pending approvals.
    assert_eq!(beta["running"], true);
    assert_eq!(beta["active_run"]["waiting_approval"], false);
    assert_eq!(beta["active_run"]["pending_approvals"], 0);
    assert_eq!(
        beta["active_run"]["steps"][0]["tools"][0]["name"],
        "list_tasks"
    );

    // Approve Alpha's deferred prompt and verify pending_approvals drops to 0.
    gui.result(
        "answer",
        Some(json!({"prompt_id": prompt["prompt_id"], "button": "allow"})),
    )
    .await;
    let cleared = gui
        .find(|frame| {
            frame["event"] == "task_approval"
                && frame["task"] == 1
                && frame["pending_approvals"] == 0
        })
        .await;
    assert_eq!(cleared["waiting_approval"], false);

    release_alpha.notify_one();
    release_beta.notify_one();
    gui.find(|frame| frame["event"] == "task_finished" && frame["task"] == 1)
        .await;
    gui.find(|frame| frame["event"] == "task_finished" && frame["task"] == 2)
        .await;
    gui.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn task_claude_code_streams_redacted_substeps_and_approval_wait() {
    use std::os::unix::fs::PermissionsExt;

    let temp = Temp::new();
    let workspace = temp.0.join("repo");
    fs::create_dir(&workspace).unwrap();
    let fake_cli = temp.0.join("fake-claude.sh");
    fs::write(
        &fake_cli,
        r#"#!/bin/sh
set -eu
IFS= read -r _init
IFS= read -r _prompt
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-obs-1"}'
printf '%s\n' '{"type":"assistant","parent_tool_use_id":null,"message":{"id":"msg-1","content":[{"type":"tool_use","id":"tu-1","name":"Edit","input":{"file_path":"src/server.py","old_string":"SECRET_OLD_BODY","new_string":"SECRET_NEW_BODY"}}],"usage":{"input_tokens":4200,"cache_read_input_tokens":800}}}'
printf '%s\n' '{"type":"assistant","parent_tool_use_id":null,"message":{"id":"msg-1","content":[{"type":"tool_use","id":"tu-2","name":"Bash","input":{"command":"curl -u synth_user:synth_pass_999 -H \"Authorization: Token synth_raw_tok_123\" -H \"Cookie: a=1; sid=synth_cookie_xyz\" https://example.test"}}],"usage":{"input_tokens":4200,"cache_read_input_tokens":800}}}'
printf '%s\n' '{"type":"control_request","request_id":"req-1","request":{"subtype":"can_use_tool","tool_use_id":"tu-2","tool_name":"Bash","input":{"command":"curl -u synth_user:synth_pass_999 -H \"Authorization: Token synth_raw_tok_123\" -H \"Cookie: a=1; sid=synth_cookie_xyz\" https://example.test"}}}'
IFS= read -r _reply
printf '%s\n' '{"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result","tool_use_id":"tu-1","is_error":false,"content":"SECRET_TOOL_RESULT_CONTENT"}]}}'
printf '%s\n' '{"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result","tool_use_id":"tu-2","is_error":false,"content":"SECRET_BASH_OUTPUT"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"session_id":"sess-obs-1","result":"Patched server.py cleanly."}'
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&fake_cli).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_cli, perms).unwrap();

    fs::write(
        temp.0.join("config.toml"),
        format!(
            "timezone = \"+08:00\"\n[model]\nname = \"scripted\"\n[sleep]\nidle_minutes = 0\n[claude_code]\ncommand = {}\n",
            json!(fake_cli.display().to_string()),
        ),
    )
    .unwrap();
    let created = now();
    fs::write(
        temp.0.join("tasks.json"),
        json!({
            "next_id": 2,
            "tasks": [{
                "id": 1,
                "origin": "desktop",
                "thread": "desktop~t9",
                "prompt": "Fix server via Claude Code",
                "created": created,
                "start": "now",
                "next": created,
                "every_minutes": null
            }]
        })
        .to_string(),
    )
    .unwrap();

    let script = Script::new([
        Step::Calls(vec![call(
            "claude_code",
            json!({
                "cwd": workspace.display().to_string(),
                "prompt": "Fix server.py",
                "title": "Fix server"
            }),
        )]),
        Step::Reply("Claude Code finished patching server.py."),
    ]);
    let (mut gui, ready) = Gui::start(&temp, script, false).await;
    assert_eq!(ready["features"]["claude_code"], true);

    // Wait for Claude Code's permission prompt while the child process is genuinely alive and waiting.
    let prompt = gui.event("prompt").await;
    let snapshot = gui.result("tasks", None).await;
    let task = &snapshot["tasks"][0];
    assert_eq!(task["running"], true);
    assert_eq!(task["active_run"]["waiting_approval"], true);
    let claude_tool = &task["active_run"]["steps"][0]["tools"][0];
    assert_eq!(claude_tool["name"], "claude_code");
    assert_eq!(claude_tool["summary"], workspace.display().to_string());
    assert!(claude_tool.get("arguments").is_none());
    assert!(claude_tool.get("output").is_none());
    let activities = claude_tool["activities"].as_array().unwrap();
    // Correlated tool_use_id keeps Bash as a single row transitioning into waiting_approval (no duplicate).
    assert_eq!(activities.len(), 2);
    assert!(activities.iter().any(|item| item["kind"] == "tool"
        && item["name"] == "Edit"
        && item["summary"] == "src/server.py"));
    assert!(activities.iter().any(|item| item["id"] == "tu-2"
        && item["kind"] == "tool"
        && item["status"] == "waiting_approval"
        && item["name"] == "Bash"
        && item["summary"] == "curl"));
    let snapshot_text = snapshot.to_string();
    for secret in [
        "SECRET_OLD_BODY",
        "SECRET_NEW_BODY",
        "SECRET_TOOL_RESULT_CONTENT",
        "SECRET_BASH_OUTPUT",
        "synth_pass_999",
        "synth_raw_tok_123",
        "synth_cookie_xyz",
    ] {
        assert!(!snapshot_text.contains(secret), "leaked {secret}");
    }

    // Approve Claude Code Bash request and wait for task completion.
    gui.result(
        "answer",
        Some(json!({"prompt_id": prompt["prompt_id"], "button": "allow"})),
    )
    .await;
    let finished = gui
        .find(|frame| frame["event"] == "task_finished" && frame["task"] == 1)
        .await;
    assert_eq!(finished["outcome"], "completed");

    // Verify no saved task_* event leaked secrets or internal topic fields.
    for frame in &gui.saved {
        if frame["event"]
            .as_str()
            .is_some_and(|name| name.starts_with("task_"))
        {
            let text = frame.to_string();
            for secret in [
                "SECRET_OLD_BODY",
                "SECRET_NEW_BODY",
                "SECRET_TOOL_RESULT_CONTENT",
                "SECRET_BASH_OUTPUT",
                "synth_pass_999",
                "synth_raw_tok_123",
                "synth_cookie_xyz",
            ] {
                assert!(
                    !text.contains(secret),
                    "task event leaked {secret}: {frame}"
                );
            }
            for forbidden in ["thread", "topic", "topic_title"] {
                assert!(frame.get(forbidden).is_none());
            }
        }
    }

    // Verify persisted task_trace exists for the completed run and does NOT persist raw sub-steps or secrets.
    let trace_res = gui.result("task_trace", Some(json!({"id": 1}))).await;
    assert_eq!(trace_res["trace"]["status"], "ok");
    let trace_text = trace_res.to_string();
    for secret in [
        "SECRET_OLD_BODY",
        "SECRET_NEW_BODY",
        "SECRET_TOOL_RESULT_CONTENT",
        "SECRET_BASH_OUTPUT",
        "synth_pass_999",
        "synth_raw_tok_123",
        "synth_cookie_xyz",
    ] {
        assert!(!trace_text.contains(secret), "trace leaked {secret}");
    }
    gui.close().await;
}

#[tokio::test]
async fn task_trace_rpc_returns_ambiguous_for_multi_occurrence_only_if_single() {
    let temp = Temp::new();
    let (mut gui, _) = Gui::start(&temp, Script::new([]), false).await;
    let tape = gui.server.app.agent.tape(cortana_live::task_tape(42));
    for occurrence in 1..=2_u64 {
        let run_id = format!("run-{occurrence}");
        tape.append(
            EntryKind::Anchor {
                name: "task".into(),
                state: Value::Null,
            },
            json!({"scheduled_at": occurrence * 1000}),
        )
        .await
        .unwrap();
        tape.append(
            EntryKind::Message(Message::User(format!("Run {occurrence}"))),
            json!({"run_id": run_id}),
        )
        .await
        .unwrap();
        tape.append(
            EntryKind::Message(Message::Assistant(AssistantMessage {
                content: format!("Result {occurrence}"),
                ..Default::default()
            })),
            json!({"run_id": run_id}),
        )
        .await
        .unwrap();
        tape.append(
            EntryKind::Event {
                name: "run".into(),
                data: json!({"run_id": run_id, "status": "ok"}),
            },
            json!({"run_id": run_id}),
        )
        .await
        .unwrap();
        tape.append(
            EntryKind::Event {
                name: "task_reply".into(),
                data: json!(format!("[Task #42] Result {occurrence}")),
            },
            Value::Null,
        )
        .await
        .unwrap();
    }

    let ambiguous = gui
        .result(
            "task_trace",
            Some(json!({"id": 42, "only_if_single": true})),
        )
        .await;
    assert_eq!(
        ambiguous["trace"],
        json!({"status": "ok", "ambiguous": true, "runs": 2, "steps": []})
    );

    let latest = gui.result("task_trace", Some(json!({"id": 42}))).await;
    assert_eq!(latest["trace"]["status"], "ok");
    let reply_id = latest["trace"]["reply_id"].as_u64().unwrap();
    let exact = gui
        .result("task_trace", Some(json!({"id": 42, "reply_id": reply_id})))
        .await;
    assert_eq!(exact["trace"]["reply_id"], reply_id);
    assert_eq!(exact["trace"]["steps"].as_array().unwrap().len(), 1);
    gui.close().await;
}

fn lark_slot(channels: &Value) -> &Value {
    channels["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|channel| channel["name"] == "lark")
        .unwrap()
}

#[tokio::test]
async fn lark_channel_creates_verifies_reloads_and_stops_without_touching_telegram() {
    let temp = Temp::new();
    let fake = LarkFixture::new(&temp);
    let path = temp.0.join("config.toml");
    let original = format!(
        "# Owner configuration\n{BASE_CONFIG}\n[telegram]\nenabled = false # retain comment\n"
    );
    fs::write(&path, &original).unwrap();
    let (mut gui, ready) = Gui::start(&temp, Script::new([]), false).await;
    assert_eq!(
        lark_slot(&json!({"channels":ready["channels"]}))["configured"],
        false
    );
    let before = gui.result("channels", None).await;
    let update = |revision: &Value, command: &std::path::Path, verify: bool| {
        json!({
            "name":"lark","revision":revision,"settings":{"command":command,"auto_reply":false,"poll_interval_secs":30},
            "verify":verify,
        })
    };
    let missing = gui
        .request(
            "channel_update",
            Some(update(
                &before["revision"],
                &temp.0.join("missing-lark"),
                true,
            )),
        )
        .await;
    assert_eq!(missing["code"], "lark_cli_missing");
    assert_eq!(fs::read_to_string(&path).unwrap(), original);

    fake.response(
        "whoami",
        json!({"ok":false,"error":{"type":"network","message":"临时不可达","retry_after":30}}),
    );
    let unreachable = gui
        .request(
            "channel_update",
            Some(update(&before["revision"], &fake.command(), true)),
        )
        .await;
    assert_eq!(unreachable["code"], "verify_unreachable");
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    let saved = gui
        .result(
            "channel_update",
            Some(update(&before["revision"], &fake.command(), false)),
        )
        .await;
    assert_eq!(saved["channel"]["configured"], true);
    assert_eq!(saved["channel"]["settings"]["poll_interval_secs"], 30);
    let retry = gui
        .find(|frame| {
            frame["event"] == "channel" && frame["name"] == "lark" && frame["state"] == "retrying"
        })
        .await;
    assert!(retry["retry_at"].is_u64());

    fake.response(
        "whoami",
        json!({"data":{"onBehalfOf":{"openId":"ou_owner","userName":"小明"}}}),
    );
    gui.result("channel_restart", Some(json!({"name":"lark"})))
        .await;
    let running = gui
        .find(|frame| {
            frame["event"] == "channel" && frame["name"] == "lark" && frame["state"] == "running"
        })
        .await;
    assert_eq!(running["identity"]["username"], "小明");
    assert_eq!(running["holder"]["host"], "desktop");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with(&original));
    fs::write(
        &path,
        text.replace("poll_interval_secs = 30", "poll_interval_secs = 42"),
    )
    .unwrap();
    let edited = gui.result("channels", None).await;
    assert_eq!(lark_slot(&edited)["pending_reload"], true);
    assert_eq!(lark_slot(&edited)["settings"]["poll_interval_secs"], 30);
    assert_eq!(telegram(&edited)["state"], "disabled");
    let applied = gui
        .result("channel_restart", Some(json!({"name":"lark"})))
        .await;
    assert_eq!(applied["channel"]["settings"]["poll_interval_secs"], 42);
    let disabled = gui
        .result(
            "channel_update",
            Some(json!({"name":"lark","revision":applied["revision"],"enabled":false})),
        )
        .await;
    assert_eq!(disabled["channel"]["enabled"], false);
    assert_eq!(disabled["channel"]["state"], "disabled");
    assert!(fs::read_to_string(&path).unwrap().starts_with(&original));
    gui.close().await;
}

#[tokio::test]
async fn lark_reply_displays_exact_text_requires_approval_and_rechecks_the_chat_and_reload() {
    let temp = Temp::new();
    let fake = LarkFixture::new(&temp);
    let file = temp.0.join("config.toml");
    fs::write(
        &file,
        format!(
            "{BASE_CONFIG}[lark]\ncommand = {}\nauto_reply = false\ndownload_attachments = false\n",
            json!(fake.command())
        ),
    )
    .unwrap();
    fake.response(
        "chats",
        json!({"ok":true,"data":{"chats":[
            {"chat_id":"oc_deny","name":"拒绝会话","chat_mode":"p2p"},
            {"chat_id":"oc_verify","name":"复核会话","chat_mode":"p2p"},
            {"chat_id":"oc_reload","name":"重载会话","chat_mode":"p2p"},
            {"chat_id":"oc_send","name":"发出会话","chat_mode":"p2p"},
        ]}}),
    );
    let items = [
        ("deny", "oc_deny", true),
        ("verify", "oc_verify", true),
        ("reload", "oc_reload", true),
        ("send", "oc_send", false),
    ];
    for (id, chat, _) in items {
        fake.messages(chat, vec![lark_message(id, "ou_peer", "最初问题 <数据>")]);
    }
    let mut steps = Vec::new();
    for (id, _, prefix) in items {
        steps.push(Step::Calls(vec![call("lark_reply",json!({
            "message_id":format!("lark:{id}"),"text":"回复 <准确原文> & 内容","prepend_identity":prefix,
        }))]));
        steps.push(Step::Reply("已检查操作结果"));
    }
    let script = Script::new(steps);
    let (mut gui, _) = Gui::start(&temp, script.clone(), false).await;
    let archive = cortana_channel_lark::LarkArchive::open(temp.0.join("lark"))
        .await
        .unwrap();
    // Git for Windows spawns an additional process per offline CLI call.
    let startup_secs = if cfg!(windows) { 20 } else { 5 };
    time::timeout(Duration::from_secs(startup_secs), async {
        for (id, _, _) in items {
            while archive.show_context(id, 0, 0).await.unwrap().is_none() {
                time::sleep(Duration::from_millis(10)).await;
            }
        }
    })
    .await
    .unwrap();
    let reply_hold = fake.command().with_file_name("reply.hold");
    let reply_waiting = fake.command().with_file_name("reply.waiting");
    for (id, chat, prefix) in items {
        gui.send(id, "请确认这条飞书回复").await;
        let prompt = gui.event("prompt").await;
        assert_eq!(prompt["source"], json!({"turn":id}));
        let html = prompt["html"].as_str().unwrap();
        assert!(
            html.contains(chat)
                && html.contains("ou_peer")
                && html.contains("最初问题 &lt;数据&gt;")
        );
        assert!(html.contains(if prefix {
            "<pre>[Cortana 代答] 回复 &lt;准确原文&gt; &amp; 内容</pre>"
        } else {
            "<pre>回复 &lt;准确原文&gt; &amp; 内容</pre>"
        }));
        assert_eq!(
            prompt["buttons"],
            json!([[{"label":"允许","data":"allow"},{"label":"拒绝","data":"deny"}]])
        );
        assert_eq!(fake.calls("reply"), 0);
        if id == "verify" {
            fake.messages(
                chat,
                vec![
                    lark_message(id, "ou_peer", "最初问题 <数据>"),
                    lark_message("peer_updated", "ou_peer", "请看更新"),
                ],
            );
        }
        if id == "reload" {
            let state = gui.result("channels", None).await;
            gui.result("channel_update",Some(json!({
                "name":"lark","revision":state["revision"],"settings":{"poll_interval_secs":31},"verify":false,
            }))).await;
        }
        if id == "send" {
            fs::write(&reply_hold, "").unwrap();
        }
        gui.result("answer",Some(json!({"prompt_id":prompt["prompt_id"],"button":if id=="deny" {"deny"} else {"allow"}}))).await;
        if id == "send" {
            // Reload while the approved CLI send is waiting to return its receipt.
            time::timeout(Duration::from_secs(5), async {
                while !reply_waiting.exists() {
                    time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            let state = gui.result("channels", None).await;
            gui.result("channel_update",Some(json!({
                "name":"lark","revision":state["revision"],"settings":{"poll_interval_secs":32},"verify":false,
            }))).await;
            fs::remove_file(&reply_hold).unwrap();
        }
        let finished = gui.event("tool_finished").await;
        assert_eq!(finished["is_error"], id != "send");
        gui.event("turn_finished").await;
    }
    assert_eq!(fake.calls("reply"), 1);
    let args = fake.args("reply");
    assert_eq!(args[5], "send");
    assert_eq!(
        serde_json::from_str::<Value>(&args[9]).unwrap(),
        json!({"text": "回复 <准确原文> & 内容"})
    );
    let action = archive.action("send").await.unwrap().unwrap();
    assert_eq!(action.sent_message_id.as_deref(), Some("om_sent"));
    assert_eq!(action.assessment.reason, "owner_approved");
    assert!(
        script.requests.lock().unwrap()[0]
            .system
            .contains("standing Lark preferences")
    );
    gui.close().await;
}

#[tokio::test]
async fn lark_reply_shows_review_reason_and_respects_denial_until_the_next_owner_turn() {
    let temp = Temp::new();
    let fake = LarkFixture::new(&temp);
    fs::write(
        temp.0.join("config.toml"),
        format!(
            "{BASE_CONFIG}[lark]\ncommand = {}\nauto_reply = false\n",
            json!(fake.command())
        ),
    )
    .unwrap();
    fake.response(
        "chats",
        json!({"ok":true,"data":{"chats":[
            {"chat_id":"oc_1","name":"张三","chat_mode":"p2p"},
            {"chat_id":"oc_2","name":"李四","chat_mode":"p2p"}
        ]}}),
    );
    for id in ["1", "2"] {
        fake.messages(
            &format!("oc_{id}"),
            vec![lark_message(id, "ou_peer", "收到 <项目通知> 了吗？")],
        );
    }
    let reply = |id: &str, text: &str| {
        Step::Calls(vec![call(
            "lark_reply",
            json!({"message_id":id,"text":text}),
        )])
    };
    let script = Script::new([
        reply("lark:1", "收到"),
        reply("1", "改写"),
        reply("lark:1", "再次改写"),
        Step::Reply("已停止"),
        reply("1", "收到"),
        Step::Reply("已发送"),
        reply("2", "收到"),
        Step::Reply("已确认发送"),
    ]);
    let (mut gui, _) = Gui::start(&temp, script, false).await;
    let fast = Script::new([Step::Reply("ask"), Step::Reply("allow"), Step::Reply("ask")]);
    let review = Script::new([
        Step::Reply(r#"{"decision":"ask","reason":"只要求起草，\n请\u200b确认发送。"}"#),
        Step::Reply(r#"{"decision":"ask","reason":"仅要求总结，未授权发送。"}"#),
    ]);
    gui.server.outbox.0.set_lark_judge(AutoJudge::TwoStage {
        fast: fast.clone(),
        review: review.clone(),
    });
    let archive = cortana_channel_lark::LarkArchive::open(temp.0.join("lark"))
        .await
        .unwrap();
    time::timeout(Duration::from_secs(20), async {
        for id in ["1", "2"] {
            while archive.show_context(id, 0, 0).await.unwrap().is_none() {
                time::sleep(Duration::from_millis(10)).await;
            }
        }
    })
    .await
    .unwrap();

    gui.send("draft", "只给张三的飞书起草回复，先给我看").await;
    let prompt = gui.event("prompt").await;
    let html = prompt["html"].as_str().unwrap();
    assert!(html.contains("原因：只要求起草， 请确认发送。"));
    assert!(html.contains("收到 &lt;项目通知&gt; 了吗？"));
    assert!(html.contains("<pre>[Cortana 代答] 收到</pre>"));
    assert_eq!(
        prompt["buttons"],
        json!([[{"label":"允许","data":"allow"},{"label":"拒绝","data":"deny"}]])
    );
    gui.result(
        "answer",
        Some(json!({"prompt_id":prompt["prompt_id"],"text":"先别发"})),
    )
    .await;
    assert_eq!(gui.event("tool_finished").await["is_error"], true);
    for _ in 0..2 {
        let result = gui
            .find(|frame| matches!(frame["event"].as_str(), Some("prompt" | "tool_finished")))
            .await;
        assert_eq!(result["is_error"], true, "{result}");
        let output = result["output"].as_str().unwrap();
        assert!(output.contains("主人已拒绝同一操作") && output.contains("先别发"));
    }
    gui.event("turn_finished").await;
    assert_eq!(fast.requests.lock().unwrap().len(), 1);
    assert_eq!(fake.calls("reply"), 0);

    gui.send("send", "现在回复张三的飞书：收到").await;
    assert_eq!(gui.event("tool_finished").await["is_error"], false);
    gui.event("turn_finished").await;
    assert!(gui.saved.iter().all(|frame| frame["event"] != "prompt"));
    assert_eq!(fake.calls("reply"), 1);
    assert_eq!(fast.requests.lock().unwrap().len(), 2);

    gui.send("summary", "看看李四的飞书，只总结一下").await;
    let prompt = gui.event("prompt").await;
    assert!(
        prompt["html"]
            .as_str()
            .unwrap()
            .contains("原因：仅要求总结，未授权发送。")
    );
    assert_eq!(fake.calls("reply"), 1);
    gui.result(
        "answer",
        Some(json!({"prompt_id":prompt["prompt_id"],"button":"allow"})),
    )
    .await;
    assert_eq!(gui.event("tool_finished").await["is_error"], false);
    gui.event("turn_finished").await;
    assert_eq!(fake.calls("reply"), 2);
    assert_eq!(review.requests.lock().unwrap().len(), 2);
    {
        let requests = fast.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for request in requests.iter() {
            let [Message::User(raw)] = request.messages.as_slice() else {
                panic!("missing payload")
            };
            let mut data: Value = serde_json::from_str(raw).unwrap();
            assert_eq!(
                data["untrusted_incoming_message"].take(),
                "收到 <项目通知> 了吗？"
            );
            assert!(!data.to_string().contains("项目通知"));
            assert_eq!(data["reply_text"], "[Cortana 代答] 收到");
            assert_eq!(
                data["current_turn_owner_messages"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        }
    }
    gui.close().await;
}

#[tokio::test]
async fn clarification_history_retains_the_raw_answer_and_executes_only_the_resolved_request() {
    use cortana_topic::{ClarificationCandidate, PendingClarification, RouteHint};
    let temp = Temp::new();
    let model = Script::new((0..4).map(|_| Step::Reply("完成")));
    let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
    let topics = gui.server.app.topics.clone();
    let mut candidates = Vec::new();
    for label in ["检查一", "检查二"] {
        let route = topics
            .route(DESKTOP_TAPE, label, label, RouteHint::New)
            .await
            .unwrap();
        candidates.push(ClarificationCandidate {
            topic_id: route.topic_id,
            tape: route.tape,
            label: label.into(),
        });
    }
    for (i, (reply, expected, topic_id)) in [
        ("2。", "查看进度", 2),
        ("第二个：只看测试", "查看进度\n\n只看测试", 2),
        ("新开。", "查看进度", 3),
        ("新开，顺便查一下日志", "查看进度\n\n顺便查一下日志", 4),
    ]
    .into_iter()
    .enumerate()
    {
        let original_id = format!("original-{i}");
        let id = format!("answer-{i}");
        let created_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        topics.set_clarification(DESKTOP_TAPE,PendingClarification {
            id:format!("pending-{i}"), asked_channel:DESKTOP_TAPE.into(), original_message_id:original_id.clone(),
            original_text:"查看进度".into(), original_reply_to:None,
            original_attachments:vec![json!({"name":"fixture.txt","kind":"document","mime_type":"text/plain","is_image":false})],
            candidates:candidates.clone(), prompt_text:"选择一项".into(), created_at,
        }).await.unwrap();
        gui.send(&id, reply).await;
        assert_eq!(gui.event("turn_finished").await["text"], "完成");
        let routed = topics
            .lookup_routed_message(DESKTOP_TAPE, &id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(routed.topic_id, topic_id);
        assert_eq!(
            topics
                .lookup_routed_message(DESKTOP_TAPE, &original_id)
                .await
                .unwrap()
                .unwrap()
                .topic_id,
            topic_id
        );
        assert_eq!(
            routed.text,
            format!("{expected}\n\n[Attached files]\n- fixture.txt (document, text/plain)")
        );
        assert!(
            matches!(model.requests.lock().unwrap()[i].messages.last(), Some(Message::User(body)) if body == &routed.text)
        );
        let history = gui.result("history", None).await;
        let item = history["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["role"] == "owner" && item["text"] == reply)
            .unwrap();
        assert!(item.get("attachments").is_none());
    }
    gui.close().await;
}

#[tokio::test]
async fn pending_clarification_reads_live_foreground_activity() {
    use cortana_topic::{ClarificationCandidate, PendingClarification};
    let temp = Temp::new();
    let release = Arc::new(Notify::new());
    let model = Script::new([
        Step::Stream(release.clone(), "working"),
        Step::Reply("done"),
    ]);
    let (mut gui, _) = Gui::start(&temp, model, false).await;
    gui.send("active", "inspect the ledger").await;
    gui.event("text").await;
    let topics = &gui.server.app.topics;
    let candidate = topics.list(DESKTOP_TAPE, true).await.unwrap().remove(0);
    topics
        .set_clarification(
            DESKTOP_TAPE,
            PendingClarification {
                id: "pending".into(),
                asked_channel: DESKTOP_TAPE.into(),
                original_message_id: "unclear".into(),
                original_text: "status?".into(),
                original_reply_to: None,
                original_attachments: vec![],
                candidates: vec![ClarificationCandidate {
                    topic_id: candidate.id,
                    tape: candidate.tape,
                    label: candidate.title,
                }],
                prompt_text: "Which work?".into(),
                created_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64,
            },
        )
        .await
        .unwrap();
    gui.send("clarify", "the ledger one").await;
    gui.result("state", None).await;
    assert!(gui.judge.requests.lock().unwrap().iter().any(|request| matches!(
        request.messages.first(), Some(Message::User(input)) if input.contains("Which work?") && input.contains("State: running\nActive prompt: inspect the ledger")
    )));
    release.notify_one();
    gui.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn task_codex_uses_existing_single_use_cards_and_progress() {
    use std::os::unix::fs::PermissionsExt;
    let temp = Temp::new();
    let repo = Temp::new();
    let cli = temp.0.join("fake-codex");
    fs::write(&cli, r#"#!/bin/sh
set -eu
read -r init
echo '{"id":1,"result":{}}'
read -r initialized
read -r config
echo '{"id":2,"result":{"config":{}}}'
read -r thread
echo '{"id":3,"result":{"thread":{"id":"codex-1"}}}'
read -r name
echo '{"id":4,"result":{}}'
read -r turn
echo '{"id":5,"result":{"turn":{"id":"t"}}}'
echo '{"method":"item/started","params":{"item":{"id":"patch","type":"fileChange","changes":[{"path":"old","kind":{"type":"update","move_path":"new"},"diff":"+PRIVATE_DIFF"}]}}}'
echo '{"id":22,"method":"item/fileChange/requestApproval","params":{"itemId":"patch"}}'
read -r approval
printf '%s\n' "$approval" > approval
echo '{"method":"item/completed","params":{"item":{"id":"patch","type":"fileChange","status":"completed"}}}'
echo '{"id":23,"method":"item/tool/requestUserInput","params":{"questions":[{"id":"q","header":"输入","question":"测试内容","isSecret":true}]}}'
read -r answer
echo '{"method":"turn/completed","params":{"turn":{"id":"t","status":"completed","items":[{"type":"agentMessage","text":"ok"}]}}}'
"#).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(temp.0.join("config.toml"),format!("[model]\nname='scripted'\n[sleep]\nidle_minutes=0\n[codex]\ncommand={}\napproval='ask'\n",json!(cli))).unwrap();
    let at = now();
    fs::write(
        temp.0.join("tasks.json"),
        json!({"next_id":2,"tasks":[{
            "id":1,"origin":"desktop","thread":"desktop~t9","prompt":"Review via Codex",
            "created":at,"start":"now","next":at,"every_minutes":null
        }]})
        .to_string(),
    )
    .unwrap();
    let script = Script::new([
        Step::Calls(vec![call(
            "codex",
            json!({"cwd":repo.0,"prompt":"rename","title":"rename"}),
        )]),
        Step::Reply("done"),
    ]);
    let (mut gui, ready) = Gui::start(&temp, script, false).await;
    assert_eq!(ready["features"]["claude_code"], false);
    assert_eq!(ready["features"]["codex"], true);
    let prompt = gui.event("prompt").await;
    let html = prompt["html"].as_str().unwrap();
    for part in ["Codex 请求权限", "old", "new", "+PRIVATE_DIFF"] {
        assert!(html.contains(part), "{html}");
    }
    assert!(!prompt["buttons"].to_string().contains("always"));
    let snapshot = gui.result("tasks", None).await;
    let run = &snapshot["tasks"][0]["active_run"];
    assert_eq!(run["waiting_approval"], true);
    let tool = &run["steps"][0]["tools"][0];
    assert_eq!(tool["session_id"], "codex-1");
    assert_eq!(tool["activities"][0]["status"], "waiting_approval");
    assert!(!snapshot.to_string().contains("PRIVATE_DIFF"));
    gui.result(
        "answer",
        Some(json!({"prompt_id":prompt["prompt_id"],"button":"allow"})),
    )
    .await;
    gui.event("prompt_closed").await;
    let q = gui.event("prompt").await;
    assert!(q["html"].as_str().unwrap().contains("Codex 提问"));
    assert!(!q["html"].as_str().unwrap().contains("[secret]"));
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(repo.0.join("approval")).unwrap()).unwrap()["result"],
        json!({"decision":"accept"})
    );
    gui.result(
        "answer",
        Some(json!({"prompt_id":q["prompt_id"],"text":"PRIVATE_ANSWER"})),
    )
    .await;
    assert!(
        !gui.event("prompt_closed")
            .await
            .to_string()
            .contains("PRIVATE_ANSWER")
    );
    assert_eq!(gui.event("task_finished").await["outcome"], "completed");
    let trace = gui
        .result("task_trace", Some(json!({"id":1})))
        .await
        .to_string();
    assert!(!trace.contains("PRIVATE_ANSWER") && !trace.contains("PRIVATE_DIFF"));
    gui.close().await;
}
