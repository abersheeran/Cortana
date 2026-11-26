use crate::prompt_surface::PromptContext;
use cortana_live::Outbox;
use std::collections::VecDeque;
use std::{
    future::pending,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use async_trait::async_trait;
use cortana_claude_code::{Approver as ClaudeApprover, Choice, Question, SessionInfo};
use cortana_core::{
    AssistantMessage, Delta, EntryKind, LlmRequest, LlmResponse, Message, Model, RunContext, Tape,
    ToolCall, ToolContext,
};
use cortana_memory::Memory;
use cortana_shell::{ApprovalMode, Shell, ShellConfig};
use cortana_skills::{Skills, SkillsConfig};
use tokio::{
    io::{BufReader, DuplexStream, Lines, ReadHalf, WriteHalf},
    sync::{Notify, oneshot},
    task::JoinHandle,
};

use super::*;
use crate::{
    app::{AppSettings, Ask},
    channels::Host,
    claude_prompts::Owners,
    test_support::{BotApi, BotReply, TOKEN, Temp, USER, no_processes},
};

enum Step {
    Calls(Vec<ToolCall>),
    Reply(&'static str),
    Wait(Arc<Notify>, Vec<ToolCall>),
    Stream(Arc<Notify>, &'static str),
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
            Step::Stream(release, text) => {
                on_delta(Delta::Text(text.into()));
                release.notified().await;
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
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        Ok(LlmResponse {
            message: AssistantMessage {
                content: if request.system.starts_with("Give this topic a title") {
                    "测试话题"
                } else {
                    "continue"
                }
                .into(),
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
        let (desktop, frames) = Desktop::channel();
        let owner = Arc::new(Owners::new(Some(desktop.clone()), None));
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
                    judge_kind: cortana_topic::JudgeKind::OpenAi,
                    max_steps: None,
                    persona: "Test persona".into(),
                    live: config.live,
                    claude_code: claude_code.clone(),
                    shell,
                    mcp: mcp.clone(),
                    skills,
                    home: Some(temp.0.clone()),
                    ask: Some(owner.clone()),
                },
            )
            .unwrap(),
        );
        owner.bind_topics(&app);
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
            claude_code,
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

#[tokio::test]
async fn ready_status_and_request_validation() {
    let temp = Temp::new();
    let (mut gui, mut ready) = Gui::start(&temp, Script::new([]), false).await;
    assert_eq!(ready["protocol"], 3);
    assert_eq!(ready["channels"][0]["name"], "desktop");
    assert_eq!(ready["channels"][1]["state"], "disabled");
    assert_eq!(ready["model"], "scripted");
    assert_eq!(ready["tape"], "desktop");
    assert_eq!(ready["timezone"], "+08:00");
    assert_eq!(
        ready["features"],
        json!({
            "claude_code": false, "shell": null, "mcp": false, "sleep_idle_minutes": 0,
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
    assert_eq!(gui.result("state", None).await["queued"], 2);
    let queued = gui
        .find(|frame| frame["event"] == "activity" && frame["queued"] == 2)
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
            "event":"turn_finished", "turn":"one", "topic":1, "text":"Final reply", "error":null, "cancelled":false,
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
    assert_eq!(items.len(), 7);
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
    assert!(items[4]["text"].as_str().unwrap().contains("MCP 未配置"));
    assert_eq!(items[6]["text"], "After command");
    assert!(items[6].get("tools").is_none());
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
    assert_eq!(prompt["topic"], 1);
    assert_eq!(prompt["source"], json!({"turn":"allow"}));
    assert!(prompt["topic_title"].is_string());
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
    gui.result(
        "send",
        Some(json!({"message_id":"queued", "text":"A concurrent turn", "topic":"new"})),
    )
    .await;
    let state = gui.result("state", None).await;
    assert_eq!(state["turns"][0]["turn"], "cancel");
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
    assert_eq!(
        gui.find(|frame| frame["event"] == "turn_finished" && frame["turn"] == "cancel")
            .await,
        json!({
            "event":"turn_finished", "turn":"cancel", "topic":1, "text":null, "error":null, "cancelled":true,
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
    assert_eq!(gui.result("tasks", None).await, json!({"tasks":[]}));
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
    assert_eq!(ready["protocol"], 3);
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
            Arc::new(ContinueTopic),
            Arc::new(SqliteTapeStore::open(temp.0.join("transcripts.db")).unwrap()),
            Memory::open(temp.0.join("memory")).unwrap(),
            AppSettings {
                context_tokens: 64_000,
                judge_kind: cortana_topic::JudgeKind::OpenAi,
                max_steps: config.max_steps,
                persona: "Offline CLI".into(),
                live: config.live,
                claude_code: None,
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
    assert_eq!(origin.len(), 1);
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
        .open(temp.0.join("telegram.lock"))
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
        .open(temp.0.join("telegram.lock"))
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
        .open(temp.0.join("telegram.lock"))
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
async fn desktop_runs_three_topics_and_merges_the_waiting_topics_messages_in_order() {
    let temp = Temp::new();
    let a = Arc::new(Notify::new());
    let b = Arc::new(Notify::new());
    let c = Arc::new(Notify::new());
    let model = Script::new([
        Step::Stream(a, "stream A"),
        Step::Stream(b.clone(), "stream B"),
        Step::Stream(c, "stream C"),
        Step::Reply("combined answer"),
    ]);
    let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
    for (topic, id) in ["a", "b", "c"].into_iter().enumerate() {
        gui.result(
            "send",
            Some(json!({"message_id":id, "text":format!("subject {id}"), "topic":"new"})),
        )
        .await;
        let routed = gui
            .find(|frame| frame["event"] == "routed" && frame["message_id"] == id)
            .await;
        assert_eq!(routed["topic"], topic + 1);
        assert_eq!(routed["how"], "explicit");
        let delta = gui
            .find(|frame| frame["event"] == "text" && frame["turn"] == id)
            .await;
        assert!(delta["delta"].as_str().unwrap().starts_with("stream "));
    }
    for (id, text, topic) in [
        ("d", "fourth prompt", json!("new")),
        ("d2", "follow-up", json!(4)),
    ] {
        gui.result(
            "send",
            Some(json!({"message_id":id, "text":text, "topic":topic})),
        )
        .await;
    }
    let topic = gui
        .find(|frame| frame["event"] == "topic" && frame["id"] == 4 && frame["queued"] == 2)
        .await;
    assert_eq!(topic["state"], "queued");
    assert_eq!(
        gui.result("state", None).await["turns"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(gui.result("topics", None).await["topics"][0]["id"], 4);
    gui.result(
        "send",
        Some(json!({"message_id":"e","text":"cancel before start","topic":"new"})),
    )
    .await;
    assert_eq!(
        gui.result("stop", Some(json!({"turn":"e"}))).await,
        json!({"stopped":["e"]})
    );
    let skipped = gui
        .find(|frame| frame["event"] == "turn_finished" && frame["turn"] == "e")
        .await;
    assert_eq!(skipped["cancelled"], true);
    assert!(
        gui.server
            .app
            .agent
            .tape("desktop~t5")
            .entries()
            .await
            .unwrap()
            .is_empty()
    );
    b.notify_one();
    let interjected = gui
        .find(|frame| frame["event"] == "interjected" && frame["message_id"] == "d2")
        .await;
    assert_eq!(interjected["turn"], "d");
    gui.find(|frame| frame["event"] == "turn_finished" && frame["turn"] == "d")
        .await;
    {
        let requests = model.requests.lock().unwrap();
        assert!(
            matches!(&requests[3].messages[..], [Message::User(a), Message::User(b)]
            if a == "fourth prompt" && b.ends_with("follow-up"))
        );
    }

    assert_eq!(
        gui.result("stop", Some(json!({"topic":1}))).await,
        json!({"stopped":["a"]})
    );
    assert_eq!(
        gui.result("stop", Some(json!({}))).await,
        json!({"stopped":["c"]})
    );
    assert_eq!(gui.result("state", None).await["turns"], json!([]));
    gui.close().await;
}

#[tokio::test]
async fn desktop_retopic_cancels_the_source_and_resends_the_original_text() {
    let temp = Temp::new();
    let hold = Arc::new(Notify::new());
    let model = Script::new([
        Step::Stream(hold, "wrong topic"),
        Step::Reply("answer after move"),
    ]);
    let (mut gui, _) = Gui::start(&temp, model.clone(), false).await;
    let original = "  keep the whitespace\n";
    gui.send("move-me", original).await;
    gui.event("text").await;
    assert!(
        gui.request("retopic", Some(json!({"message_id":"move-me","topic":99})))
            .await["error"]
            .as_str()
            .unwrap()
            .contains("Unknown topic")
    );
    assert_eq!(
        gui.result("retopic", Some(json!({"message_id":"move-me","topic":1})))
            .await["topic"],
        1
    );
    assert_eq!(
        gui.result("state", None).await["turns"][0]["turn"],
        "move-me"
    );
    assert_eq!(
        gui.result(
            "retopic",
            Some(json!({"message_id":"move-me","topic":"new"}))
        )
        .await["topic"],
        2
    );
    let cancelled = gui
        .find(|frame| frame["event"] == "turn_finished" && frame["topic"] == 1)
        .await;
    assert_eq!(cancelled["cancelled"], true);
    let routed = gui
        .find(|frame| frame["event"] == "routed" && frame["how"] == "moved")
        .await;
    assert_eq!(routed["message_id"], "move-me");
    assert_eq!(routed["topic"], 2);
    assert_eq!(
        gui.find(|frame| frame["event"] == "turn_finished" && frame["topic"] == 2)
            .await["text"],
        "answer after move"
    );
    let source = gui
        .server
        .app
        .agent
        .tape(DESKTOP_TAPE)
        .entries()
        .await
        .unwrap();
    assert!(source.iter().any(|entry| matches!(&entry.kind,
        EntryKind::Message(Message::User(text)) if text == crate::hub::MOVE_IGNORE_FRAME)));
    let history = gui.result("history", Some(json!({"topic":1}))).await;
    assert_eq!(history["items"].as_array().unwrap().len(), 1);
    assert_eq!(history["items"][0]["text"], original);
    let target = gui.result("history", Some(json!({"topic":2}))).await;
    assert_eq!(target["items"][0]["text"], original);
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
    assert_eq!(items[0]["topic"], 2);
    assert_eq!(items[0]["tools"], json!([{"name":"beta","is_error":true}]));
    assert_eq!(items[1]["topic"], 1);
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
async fn desktop_task_from_topic_two_keeps_its_topic_prompt_and_delivery() {
    let temp = Temp::new();
    let release = Arc::new(Notify::new());
    let (mut gui, _) = Gui::start(&temp, Arc::new(TopicTaskModel(release.clone())), true).await;
    gui.send("hold", "Hold topic one").await;
    gui.event("reasoning").await;
    gui.result(
        "send",
        Some(json!({"message_id":"schedule", "text":"Schedule a check", "topic":"new"})),
    )
    .await;
    let prompt = gui.event("prompt").await;
    assert_eq!(prompt["topic"], 2);
    assert_eq!(prompt["source"], json!({"task":1}));
    assert!(prompt["html"].as_str().unwrap().contains("来源：后台任务"));
    assert!(prompt["html"].as_str().unwrap().contains("话题："));
    let tasks = gui.result("tasks", None).await;
    assert_eq!(tasks["tasks"][0]["topic"], 2);
    assert_eq!(tasks["tasks"][0]["thread"], "desktop~t2");
    assert!(tasks["tasks"][0]["topic_title"].is_string());
    gui.result(
        "answer",
        Some(json!({"prompt_id":prompt["prompt_id"],"button":"allow"})),
    )
    .await;
    let message = gui.event("message").await;
    assert_eq!(message["topic"], 2);
    assert_eq!(message["task"], 1);
    assert_eq!(message["text"], "[Task #1] Checked");
    assert_eq!(
        gui.result("state", None).await["turns"],
        json!([{"turn":"hold","topic":1}])
    );
    let history = gui.result("history", Some(json!({"topic":2}))).await;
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
async fn desktop_mcp_status_reads_mounts_from_the_requested_topic() {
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
    fs::write(temp.0.join("mcp-catalog.json"), json!({"version":1,"servers":{"local":{
        "config_hash":format!("{hash:016x}"), "fetched_at":now(), "has_resources":false,
        "tools":[{"name":"lookup", "description":"Read locally", "inputSchema":{"type":"object"}}],
    }}}).to_string()).unwrap();
    let (mut gui, _) = Gui::start(&temp, Script::new([]), false).await;
    for (id, input) in [("one", "First"), ("two", "Second")] {
        gui.server
            .app
            .topics
            .route(DESKTOP_TAPE, id, input, RouteHint::New)
            .await
            .unwrap();
    }
    gui.server
        .app
        .agent
        .tape("desktop~t2")
        .event("mcp_mount", json!({"tool":"local__lookup"}))
        .await
        .unwrap();
    let first = gui.result("mcp_status", Some(json!({"topic":1}))).await;
    let second = gui.result("mcp_status", Some(json!({"topic":2}))).await;
    assert_eq!(first["mounted"], json!([]));
    assert_eq!(second["mounted"], json!(["local__lookup"]));
    assert_eq!(
        gui.result("mcp_status", None).await["mounted"],
        second["mounted"]
    );
    assert_eq!(
        gui.request("mcp_status", Some(json!({"topic":3}))).await["error"],
        "Unknown topic 3"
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
