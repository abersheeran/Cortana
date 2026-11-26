use std::{
    future::pending,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use cortana_claude_code::{Approver as ClaudeApprover, Choice, Question, SessionInfo};
use cortana_core::{
    AssistantMessage, Delta, EntryKind, LlmRequest, LlmResponse, Message, Model, RunContext,
    ToolCall,
};
use cortana_memory::Memory;
use cortana_shell::{ApprovalMode, Shell, ShellConfig};
use cortana_skills::{Skills, SkillsConfig};
use tokio::{
    io::{BufReader, DuplexStream, Lines, ReadHalf, WriteHalf},
    sync::Notify,
    task::JoinHandle,
};

use super::*;
use crate::{
    app::{AppSettings, Ask},
    claude_prompts::OwnerPrompts,
};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cortana-desktop-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

enum Step {
    Calls(Vec<ToolCall>),
    Reply(&'static str),
    Wait(Arc<Notify>, Vec<ToolCall>),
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
        match step {
            Step::Calls(calls) => message.tool_calls = calls,
            Step::Reply(text) => {
                on_delta(Delta::Text(text.into()));
                message.content = text.into();
            }
            Step::Wait(release, calls) => {
                on_delta(Delta::Reasoning("checking".into()));
                release.notified().await;
                message.tool_calls = calls;
            }
        }
        Ok(LlmResponse {
            message,
            ..Default::default()
        })
    }
}

struct ContinueTopic;

#[async_trait]
impl Model for ContinueTopic {
    async fn complete(
        &self,
        _: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        Ok(LlmResponse {
            message: AssistantMessage {
                content: "continue".into(),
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
    running: JoinHandle<Result<(), BoxError>>,
    next_id: u64,
    saved: VecDeque<Value>,
}

impl Gui {
    async fn start(temp: &Temp, model: Arc<Script>, shell: bool) -> (Self, Value) {
        let (desktop, frames) = Desktop::channel();
        let owner = Arc::new(OwnerPrompts::Desktop(desktop.clone()));
        let home = temp.0.join("home");
        fs::create_dir(&home).unwrap();
        let shell = shell.then(|| {
            Shell::new(
                ShellConfig {
                    program: "/bin/zsh".into(),
                    args: vec!["-f".into(), "-c".into()],
                    env: [("HOME".into(), home.display().to_string())].into(),
                    home,
                    approval: ApprovalMode::Ask,
                    allow: Vec::new(),
                },
                owner.clone(),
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
        if shell.is_some() {
            status["features"]["shell"] = json!("ask");
        }
        let claude_code = config
            .claude_code
            .map(|settings| ClaudeCode::open(settings, owner.clone()).unwrap());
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
        let app = Arc::new(
            App::new(
                model,
                Arc::new(ContinueTopic),
                store.clone(),
                Memory::open(temp.0.join("memory")).unwrap(),
                AppSettings {
                    context_tokens: 64_000,
                    max_steps: 100,
                    persona: "Test persona".into(),
                    live: config.live,
                    claude_code: claude_code.clone(),
                    shell,
                    mcp: mcp.clone(),
                    skills,
                    home: Some(temp.0.clone()),
                    ask: Some(owner),
                },
            )
            .unwrap(),
        );
        let server = Arc::new(Server {
            desktop,
            app,
            store,
            status,
            claude_code,
            mcp,
            mcp_configured: config.mcp_configured,
        });
        let (client, backend) = io::duplex(32 * 1024);
        let (input, output) = io::split(backend);
        let (stdout, stdin) = io::split(client);
        let running = tokio::spawn(server.clone().serve(
            BufReader::new(input),
            output,
            frames,
            pending(),
        ));
        let mut gui = Self {
            stdin,
            stdout: BufReader::new(stdout).lines(),
            server,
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
        self.find(|frame| frame["id"] == id).await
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

#[tokio::test]
async fn ready_status_and_request_validation() {
    let temp = Temp::new();
    let (mut gui, mut ready) = Gui::start(&temp, Script::new([]), false).await;
    assert_eq!(ready["protocol"], 1);
    assert_eq!(ready["model"], "scripted");
    assert_eq!(ready["tape"], "desktop");
    assert_eq!(ready["timezone"], "+08:00");
    assert_eq!(
        ready["features"],
        json!({
            "claude_code": false, "shell": null, "mcp": false, "telegram": false, "sleep_idle_minutes": 0,
        })
    );
    ready.as_object_mut().unwrap().remove("event");
    assert_eq!(gui.result("status", None).await, ready);
    assert_eq!(
        gui.result("state", None).await,
        json!({
            "busy": false, "queued": 0, "turn": null, "sleeping": false, "tasks_running": 0,
        })
    );
    assert_eq!(gui.result("stop", None).await, json!({"stopped": false}));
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
    for (method, params) in [
        ("send", json!({"message_id":"m", "text":" \t"})),
        ("send", json!({"message_id":"m", "text":1})),
        ("send", json!(["m", "text"])),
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
async fn streams_turns_and_only_interjects_before_a_command_barrier() {
    let temp = Temp::new();
    let release = Arc::new(Notify::new());
    let progress = "桌面".repeat(260);
    let script = Script::new([
        Step::Wait(
            release.clone(),
            vec![
                call("reply", json!({"text": progress})),
                call("missing_offline_tool", json!({})),
            ],
        ),
        Step::Reply("Final reply"),
        Step::Reply("After command"),
    ]);
    let (mut gui, _) = Gui::start(&temp, script.clone(), false).await;
    gui.send("one", "start").await;
    assert_eq!(gui.event("turn_started").await["turn"], "one");
    assert_eq!(gui.event("reasoning").await["delta"], "checking");
    gui.send("two", "progress?").await;
    gui.send("command", "/mcp").await;
    gui.send("three", "after the command").await;
    assert_eq!(gui.result("state", None).await["queued"], 3);
    let queued = gui
        .find(|frame| frame["event"] == "activity" && frame["queued"] == 3)
        .await;
    assert_eq!(queued["busy"], true);
    assert!(queued.get("turn").is_none());
    release.notify_one();

    let start = gui.event("tool_started").await;
    assert_eq!(start["call_id"], "call-reply");
    assert_eq!(start["arguments"].as_str().unwrap().chars().count(), 500);
    assert!(start["arguments"].as_str().unwrap().ends_with('…'));
    let reply = gui.event("message").await;
    assert_eq!(reply["kind"], "reply");
    assert_eq!(reply["turn"], "one");
    assert_eq!(reply["text"], progress);
    assert!(reply["at"].is_u64());
    let finish = gui.event("tool_finished").await;
    assert_eq!(finish["name"], "reply");
    assert_eq!(finish["is_error"], false);
    assert_eq!(gui.event("tool_finished").await["is_error"], true);
    let interjected = gui.event("interjected").await;
    assert_eq!(interjected["turn"], "one");
    assert_eq!(interjected["message_id"], "two");
    assert_eq!(gui.event("text").await["delta"], "Final reply");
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
            if text == &format!("{}progress?", crate::app::INTERJECTION_FRAME))
        );
        assert_eq!(requests.len(), 3);
    }

    let history = gui.result("history", None).await;
    let items = history["items"].as_array().unwrap();
    assert_eq!(items.len(), 6);
    assert_eq!(items[0]["role"], "owner");
    assert_eq!(items[1]["source"], "reply");
    assert_eq!(items[1]["text"], progress);
    assert_eq!(items[2]["text"], "progress?");
    assert_eq!(
        items[3]["tools"],
        json!([
            {"name":"reply", "is_error":false}, {"name":"missing_offline_tool", "is_error":true},
        ])
    );
    assert_eq!(items[5]["text"], "After command");
    assert!(items[5].get("tools").is_none());
    let older = gui
        .result("history", Some(json!({"before":items[3]["id"], "limit":1})))
        .await;
    assert_eq!(older, json!({"items":[items[2]], "more":true}));
    gui.close().await;
}

#[tokio::test]
async fn shell_approvals_and_stop_close_prompts_without_dropping_queued_turns() {
    let temp = Temp::new();
    let script = Script::new([
        shell_call("printf 'desktop shell ok'"),
        Step::Reply("Allowed"),
        shell_call("touch should-not-exist"),
        Step::Reply("Denied"),
        shell_call("touch cancelled-shell"),
        Step::Reply("Queued"),
    ]);
    let (mut gui, ready) = Gui::start(&temp, script, true).await;
    assert_eq!(ready["features"]["shell"], "ask");

    gui.send("allow", "Run a local check").await;
    let prompt = gui.event("prompt").await;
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
        json!([[{"label":"允许","data":"allow"},{"label":"拒绝","data":"deny"}]])
    );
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
    gui.send("queued", "A queued turn").await;
    assert_eq!(gui.result("state", None).await["turn"], "cancel");
    assert_eq!(gui.result("stop", None).await, json!({"stopped": true}));
    assert_eq!(
        gui.event("prompt_closed").await,
        json!({
            "event":"prompt_closed", "prompt_id":prompt["prompt_id"], "html":null,
        })
    );
    assert_eq!(
        gui.event("turn_finished").await,
        json!({
            "event":"turn_finished", "turn":"cancel", "text":null, "error":null, "cancelled":true,
        })
    );
    assert_eq!(gui.event("turn_finished").await["text"], "Queued");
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
    assert_eq!(gui.result("stop", None).await, json!({"stopped": false}));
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
    assert_eq!(gui.result("tasks", None).await, json!({"tasks":[]}));
    assert!(!temp.0.join("home/cancelled-task").exists());
    gui.close().await;
}

#[tokio::test]
async fn multi_select_and_free_text_use_the_same_desktop_prompt_surface() {
    let temp = Temp::new();
    let (mut gui, _) = Gui::start(&temp, Script::new([]), false).await;
    let owner = OwnerPrompts::Desktop(gui.server.desktop.clone());
    let requester = owner.clone();
    let run = RunContext {
        tape: gui.server.app.agent.tape(DESKTOP_TAPE),
        run_id: "offline".into(),
        state: Arc::default(),
        step: 1,
    };
    cortana_mcp::Owner::notify(&owner, &run, "An MCP notice")
        .await
        .unwrap();
    let notice = gui.event("message").await;
    assert_eq!(notice["kind"], "notice");
    assert_eq!(notice["text"], "An MCP notice");
    let question = tokio::spawn(async move {
        ClaudeApprover::answer(
            &requester,
            &run,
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

    let answer = tokio::spawn(async move { owner.ask(DESKTOP_TAPE, "Team <required>?").await });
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
async fn transcript_methods_query_the_shared_store_and_preserve_page_boundaries() {
    let temp = Temp::new();
    let (mut gui, _) = Gui::start(&temp, Script::new([]), false).await;
    let tape = Tape::new("other", gui.server.store.clone());
    tape.handoff("topic", json!({"title":"seed"}))
        .await
        .unwrap();
    tape.append(
        EntryKind::Message(Message::User(format!(
            "{}Élan needle {}",
            "点".repeat(350),
            "中".repeat(300)
        ))),
        Value::Null,
    )
    .await
    .unwrap();
    tape.event("record", json!({"details": "长".repeat(4001)}))
        .await
        .unwrap();
    let desktop = Tape::new(DESKTOP_TAPE, gui.server.store.clone());
    desktop
        .append(
            EntryKind::Message(Message::User("Élan without the other term".into())),
            Value::Null,
        )
        .await
        .unwrap();

    let tapes = gui.result("tapes", None).await;
    assert_eq!(tapes["tapes"][0]["name"], "desktop");
    assert_eq!(tapes["tapes"][1]["name"], "other");
    assert_eq!(tapes["tapes"][1]["entries"], 3);
    let hits = gui
        .result("transcript_search", Some(json!({"query":"ÉLAN NEEDLE"})))
        .await;
    let hits = hits["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["id"], 2);
    let excerpt = hits[0]["text"].as_str().unwrap();
    assert!(excerpt.contains("Élan needle"));
    assert_eq!(excerpt.chars().count(), 300);
    let first = gui
        .result(
            "transcript_read",
            Some(json!({"tape":"other", "from":1, "limit":1})),
        )
        .await;
    assert_eq!(first["entries"][0]["kind"], "anchor");
    assert_eq!(first["entries"][0]["text"], r#"{"title":"seed"}"#);
    assert_eq!(first["more_before"], false);
    assert_eq!(first["more_after"], true);
    let latest = gui
        .result("transcript_read", Some(json!({"tape":"other", "limit":1})))
        .await;
    assert_eq!(latest["entries"][0]["name"], "record");
    assert_eq!(
        latest["entries"][0]["text"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        4_000
    );
    assert_eq!(latest["more_before"], true);
    assert_eq!(latest["more_after"], false);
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
[claude_code]
command = "unused-test-command"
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

#[test]
fn only_one_desktop_can_lock_a_data_directory() {
    let temp = Temp::new();
    let first = lock(&temp.0).unwrap();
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
