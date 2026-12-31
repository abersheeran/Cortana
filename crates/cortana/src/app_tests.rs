use std::{
    collections::VecDeque,
    fs,
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use cortana_core::{AssistantMessage, Delta, InMemoryTapeStore, LlmRequest, LlmResponse};
use cortana_files::FilesConfig;
use cortana_live::TaskRetryPolicy;
use cortana_topic::RouteHint;
use serde_json::json;
use tokio::sync::{Notify, mpsc, oneshot};

use super::*;
use crate::hub::{Submission, Surface};

#[path = "long_run_tests.rs"]
mod long_runs;

#[path = "file_images_tests.rs"]
mod file_images;

#[path = "tool_policy_tests.rs"]
mod tool_policy;

#[path = "mcp_images_tests.rs"]
mod mcp_images;

#[path = "transcript_tests.rs"]
mod transcripts;

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(std::env::temp_dir().join(format!(
            "cortana-app-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )))
    }

    fn live_config(&self) -> LiveConfig {
        LiveConfig {
            tasks_path: self.0.join("tasks.json"),
            offset: "+08:00".parse().unwrap(),
            idle: Duration::ZERO,
            retry: TaskRetryPolicy::default(),
        }
    }

    fn app(&self, model: Arc<dyn Model>, judge: Arc<dyn Model>, store: Arc<dyn TapeStore>) -> App {
        self.app_with_context_tokens(model, judge, store, 64_000)
    }

    fn app_with_context_tokens(
        &self,
        model: Arc<dyn Model>,
        judge: Arc<dyn Model>,
        store: Arc<dyn TapeStore>,
        context_tokens: usize,
    ) -> App {
        App::new(
            model.clone(),
            judge,
            store,
            Memory::open(&self.0).unwrap(),
            AppSettings {
                context_tokens,
                ..self.settings(model)
            },
        )
        .unwrap()
    }

    fn settings(&self, model: Arc<dyn Model>) -> AppSettings {
        AppSettings {
            skills: self.skills(model.clone()),
            data_dir: self.0.clone(),
            context_tokens: 64_000,
            compact_model: model,
            compact_timeout: Duration::from_secs(60),
            max_steps: None,
            persona: "Persona".into(),
            live: self.live_config(),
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
            files: Some(Files::new(
                FilesConfig {
                    home: Some(self.0.clone()),
                    images_dir: self.0.join("file-images"),
                    ..Default::default()
                },
                Arc::new(crate::file_prompts::FileAuthorizer {
                    owners: Arc::new(Owners::default()),
                    policy: crate::test_support::local_policy(&self.0),
                }),
            )),
            shell: None,
            mcp: None,
            home: Some(self.0.clone()),
            ask: None,
        }
    }

    fn skills(&self, model: Arc<dyn Model>) -> Skills {
        Skills::open(
            cortana_skills::SkillsConfig {
                dir: self.0.join("installed-skills"),
                records: self.0.join("skills.json"),
                git: "git".into(),
            },
            model,
        )
        .unwrap()
    }

    async fn install_test_skill(&self) {
        let reviewer = Arc::new(Script {
            reply: Some(Ok(r#"{"findings":[]}"#)),
            ..Default::default()
        });
        let skills = self.skills(reviewer);
        let source = self.0.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(
            source.join("SKILL.md"),
            "---\nname: sample\ndescription: Test skill\n---\nBody",
        )
        .unwrap();
        skills
            .install(source.to_str().unwrap(), None, None)
            .await
            .unwrap();
    }

    fn shell(&self) -> Shell {
        Shell::new(
            cortana_shell::ShellConfig {
                env: Default::default(),
                home: self.0.clone(),
                timeout: Duration::from_secs(60),
            },
            Arc::new(crate::shell_prompts::ShellAuthorizer {
                owners: Arc::new(Owners::default()),
                policy: crate::policy::ShellPolicy {
                    local: crate::test_support::local_policy(&self.0),
                    mode: crate::policy::ApprovalMode::Allow,
                    rules: Default::default(),
                    judge: None,
                    rg_configured: false,
                },
            }),
        )
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[derive(Default)]
struct Script {
    requests: Mutex<Vec<LlmRequest>>,
    started: Notify,
    release: Notify,
    reply: Option<Result<&'static str, &'static str>>,
    tool_calls: Vec<ToolCall>,
}

#[async_trait]
impl Model for Script {
    async fn complete(
        &self,
        request: &LlmRequest,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let step = {
            let mut requests = self.requests.lock().unwrap();
            let step = requests.len();
            requests.push(request.clone());
            step
        };
        if matches!(request.messages.last(), Some(Message::User(text)) if text == "hold") {
            self.started.notify_one();
            self.release.notified().await;
        }
        if let Some(call) = self.tool_calls.get(step) {
            return Ok(LlmResponse {
                message: AssistantMessage {
                    tool_calls: vec![call.clone()],
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        let content = if let Some(reply) = self.reply {
            reply?
        } else if request
            .system
            .contains("consolidating your own long-term memory")
        {
            "Dreamed"
        } else {
            "Scripted reply"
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

#[derive(Default)]
struct TestConversation {
    queued: Mutex<VecDeque<String>>,
    sent: Mutex<Vec<String>>,
}

impl TestConversation {
    fn enqueue(&self, texts: &[&str]) {
        self.queued
            .lock()
            .unwrap()
            .extend(texts.iter().map(|&text| text.to_owned()));
    }
}

impl TestConversation {
    fn next_if(&self, accept: &dyn Fn(&str) -> bool) -> Option<String> {
        let mut queue = self.queued.lock().unwrap();
        if accept(queue.front()?) {
            queue.pop_front()
        } else {
            None
        }
    }
}

#[async_trait]
impl Conversation for TestConversation {
    fn interjection(&self, accept: &dyn Fn(&str) -> bool) -> Option<Interjection> {
        self.next_if(accept).map(|text| Interjection {
            text,
            ..Default::default()
        })
    }

    async fn send(
        &self,
        _ctx: Option<&cortana_core::ToolContext>,
        text: &str,
    ) -> Result<(), BoxError> {
        self.sent.lock().unwrap().push(text.into());
        Ok(())
    }
}

fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        id: format!("call-{name}"),
        name: name.into(),
        arguments,
    }
}

#[tokio::test]
async fn owner_commands_bypass_the_model_and_support_manual_dreaming() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let judge = Arc::new(Script {
        reply: Some(Ok("continue")),
        ..Default::default()
    });
    let store = Arc::new(InMemoryTapeStore::default());
    let app = dir.app(model.clone(), judge.clone(), store.clone());
    let conversation = Arc::new(TestConversation::default());
    let reply = async |text: &str| {
        app.respond("cli", text, Some(conversation.clone()), None)
            .await
            .unwrap()
    };
    assert!(reply("/start payload").await.contains("I'm Cortana"));
    assert!(model.requests.lock().unwrap().is_empty());
    assert_eq!(reply("remember my words").await, "Scripted reply");
    assert_eq!(reply("remember the follow-up").await, "Scripted reply");
    {
        let calls = model.requests.lock().unwrap();
        let request = &calls[0];
        assert_eq!(
            request.messages,
            [Message::User("remember my words".into())]
        );
        assert!(request.system.starts_with("Persona"));
        assert!(
            request.system.contains("Current time is ") && request.system.ends_with("(UTC+08:00).")
        );
        assert_eq!(
            request
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            [
                #[cfg(target_os = "macos")]
                "macos_ui",
                "memory",
                "memory_search",
                "reply",
                "subagent",
                "task_cancel",
                "task_create",
                "task_list",
                "transcript_read",
                "transcript_search",
                "memory_learn",
                "file_read",
                "file_write",
                "file_edit",
            ]
        );
        assert!(matches!(&calls[1].messages[..],
            [Message::User(old), Message::Assistant(_), Message::User(input)]
            if old == "remember my words" && input == "remember the follow-up"));
    }
    let entries = store.read("cli").await.unwrap();
    assert_eq!(entries.len(), 6);
    assert_eq!(
        entries[3].kind,
        EntryKind::Message(Message::User("remember the follow-up".into()))
    );
    assert_eq!(judge.requests.lock().unwrap().len(), 0);
    let report = reply("/dream").await;
    assert!(
        report.contains("Consolidated 6 entries across 1 conversation")
            && report.contains("Dreamed")
    );
    {
        let requests = model.requests.lock().unwrap();
        let dream = &requests[2];
        assert!(
            dream
                .tools
                .iter()
                .all(|tool| !tool.name.starts_with("file_")
                    && tool.name != "subagent"
                    && tool.name != "macos_ui")
        );
    }
    assert_eq!(
        reply("/dream").await,
        "No new conversations to consolidate."
    );
    assert_eq!(judge.requests.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn respond_returns_and_records_the_wrap_up_at_the_configured_step_limit() {
    let dir = Temp::new();
    let model = Arc::new(Script {
        reply: Some(Ok("Findings so far")),
        tool_calls: vec![call("task_list", json!({}))],
        ..Default::default()
    });
    let store = Arc::new(InMemoryTapeStore::default());
    let app = App::new(
        model.clone(),
        model.clone(),
        store.clone(),
        Memory::open(&dir.0).unwrap(),
        AppSettings {
            data_dir: dir.0.clone(),
            context_tokens: 64_000,
            compact_model: model.clone(),
            compact_timeout: Duration::from_secs(60),
            max_steps: Some(2),
            persona: "Persona".into(),
            live: dir.live_config(),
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
            skills: dir.skills(model.clone()),
            home: Some(dir.0.clone()),
            ask: None,
        },
    )
    .unwrap();
    let reply = app.respond("cli", "Check tasks", None, None).await.unwrap();
    assert_eq!(reply, "Findings so far");

    let entries = store.read("cli").await.unwrap();
    let last_message = entries.iter().rev().find_map(|entry| match &entry.kind {
        EntryKind::Message(message) => Some(message),
        _ => None,
    });
    assert!(matches!(
        last_message,
        Some(Message::Assistant(message)) if message.content == reply && message.tool_calls.is_empty()
    ));
    let requests = model.requests.lock().unwrap();
    let [first, last] = requests.as_slice() else {
        panic!("expected two model requests");
    };
    assert!(!first.disable_tool_calls);
    assert!(last.disable_tool_calls);
    assert!(matches!(last.messages.last(), Some(Message::Tool(result))
        if result.name == "task_list" && !result.is_error));
}

#[tokio::test]
async fn reads_interjections_before_the_next_step_and_sends_an_early_reply() {
    let dir = Temp::new();
    let model = Arc::new(Script {
        tool_calls: vec![
            call("task_list", json!({})),
            call("reply", json!({"text":"Still working"})),
        ],
        ..Default::default()
    });
    let store = Arc::new(InMemoryTapeStore::default());
    let app = dir.app(model.clone(), model.clone(), store.clone());
    let conversation = Arc::new(TestConversation::default());
    let (result, ()) = tokio::join!(
        app.respond("cli", "hold", Some(conversation.clone()), None),
        async {
            model.started.notified().await;
            conversation.enqueue(&["How is it going?", "Keep going"]);
            model.release.notify_one();
        }
    );
    assert_eq!(result.unwrap(), "Scripted reply");
    let interjections = ["How is it going?", "Keep going"]
        .map(|text| Message::User(format!("{INTERJECTION_FRAME}{text}")));
    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].messages, [Message::User("hold".into())]);
        assert_eq!(requests[1].messages[3..], interjections);
        assert!(
            matches!(requests[2].messages.last(), Some(Message::Tool(result))
            if result.name == "reply" && !result.is_error)
        );
    }
    let entries = store.read("cli").await.unwrap();
    assert!(entries[0].meta["run_id"].is_string());
    for (entry, message) in entries[3..5].iter().zip(interjections) {
        assert_eq!(entry.kind, EntryKind::Message(message));
        assert_eq!(entry.meta, entries[0].meta);
    }
    assert_eq!(*conversation.sent.lock().unwrap(), ["Still working"]);
    assert!(conversation.queued.lock().unwrap().is_empty());
    assert!(app.conversations.active.lock().unwrap().is_empty());
}

#[tokio::test]
async fn commands_and_the_messages_behind_them_stay_queued() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let app = dir.app(
        model.clone(),
        model.clone(),
        Arc::new(InMemoryTapeStore::default()),
    );
    for (tape, command) in [
        ("cli", "/dream"),
        ("telegram:1", " /start payload"),
        ("telegram:2", "/skill install https://example.org/repo"),
    ] {
        let conversation = Arc::new(TestConversation::default());
        conversation.enqueue(&[command, "hi"]);
        app.respond(tape, "Check commands", Some(conversation.clone()), None)
            .await
            .unwrap();
        let queued = conversation.queued.lock().unwrap();
        assert!(queued.iter().map(String::as_str).eq([command, "hi"]));
    }
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for request in requests.iter() {
        assert_eq!(request.messages, [Message::User("Check commands".into())]);
    }
}

#[tokio::test]
async fn lines_arriving_during_the_final_step_stay_queued() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let app = dir.app(
        model.clone(),
        model.clone(),
        Arc::new(InMemoryTapeStore::default()),
    );
    let conversation = Arc::new(TestConversation::default());
    let (result, ()) = tokio::join!(
        app.respond("cli", "hold", Some(conversation.clone()), None),
        async {
            model.started.notified().await;
            conversation.enqueue(&["Next turn"]);
            model.release.notify_one();
        }
    );
    assert_eq!(result.unwrap(), "Scripted reply");
    assert_eq!(
        conversation.next_if(&|_| true).as_deref(),
        Some("Next turn")
    );
}

#[tokio::test]
async fn reply_fails_on_a_task_tape_even_with_an_active_origin_conversation() {
    let dir = Temp::new();
    let model = Arc::new(Script {
        tool_calls: vec![call("reply", json!({"text":"Progress"}))],
        ..Default::default()
    });
    let app = dir.app(
        model.clone(),
        model.clone(),
        Arc::new(InMemoryTapeStore::default()),
    );
    let conversation = Arc::new(TestConversation::default());
    conversation.enqueue(&["For the conversation"]);
    let _registered = app.conversations.register("cli", conversation.clone());
    app.agent
        .run(
            &app.agent.tape("cortana:task:1"),
            "Task prompt",
            RunOptions {
                state: Arc::new(serde_json::Map::from_iter([(
                    "cortana.live.origin".into(),
                    "cli".into(),
                )])),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests[0].messages, [Message::User("Task prompt".into())]);
    let Some(Message::Tool(result)) = requests[1].messages.last() else {
        panic!("expected a tool result");
    };
    assert_eq!(result.name, "reply");
    assert!(result.is_error);
    assert!(
        result
            .content
            .contains("only works while answering the owner in a conversation")
    );
    assert!(
        result
            .content
            .contains("Final replies are delivered automatically")
    );
    assert!(conversation.sent.lock().unwrap().is_empty());
    assert_eq!(
        conversation.next_if(&|_| true).as_deref(),
        Some("For the conversation")
    );
}

#[tokio::test]
async fn reply_rejects_arguments_outside_its_schema() {
    let dir = Temp::new();
    let model = Arc::new(Script {
        tool_calls: [
            json!(["array"]),
            json!({}),
            json!({"text":0}),
            json!({"text":"extra field", "other":true}),
        ]
        .map(|args| call("reply", args))
        .into(),
        ..Default::default()
    });
    let app = dir.app(
        model.clone(),
        model.clone(),
        Arc::new(InMemoryTapeStore::default()),
    );
    let conversation = Arc::new(TestConversation::default());
    app.respond("cli", "Check arguments", Some(conversation.clone()), None)
        .await
        .unwrap();
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    for request in &requests[1..] {
        assert!(
            matches!(request.messages.last(), Some(Message::Tool(result))
            if result.name == "reply" && result.is_error)
        );
    }
    assert!(conversation.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cancellation_unregisters_the_conversation() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let app = dir.app(
        model.clone(),
        model.clone(),
        Arc::new(InMemoryTapeStore::default()),
    );
    let mut response = Box::pin(app.respond(
        "cli",
        "hold",
        Some(Arc::new(TestConversation::default())),
        None,
    ));
    tokio::select! {
        _ = &mut response => panic!("response completed while the model was held"),
        _ = model.started.notified() => (),
    }
    assert!(app.conversations.get("cli").is_some());
    drop(response);
    assert!(app.conversations.active.lock().unwrap().is_empty());
}

#[tokio::test]
async fn new_topic_in_the_app_excludes_the_previous_conversation_from_the_model_request() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let judge = Arc::new(Script {
        reply: Some(Ok("new")),
        ..Default::default()
    });
    let app = dir.app(
        model.clone(),
        judge.clone(),
        Arc::new(InMemoryTapeStore::default()),
    );
    let first = app
        .topics
        .route(
            "cli",
            "first",
            "The first topic",
            cortana_topic::RouteHint::Auto,
        )
        .await
        .unwrap();
    assert_eq!(
        app.respond(&first.tape, "The first topic", None, None)
            .await
            .unwrap(),
        "Scripted reply"
    );
    let second = app
        .topics
        .route(
            "cli",
            "second",
            "A separate question",
            cortana_topic::RouteHint::Auto,
        )
        .await
        .unwrap();
    assert_eq!(second.tape, "cli~t2");
    assert_eq!(
        app.respond(&second.tape, "A separate question", None, None)
            .await
            .unwrap(),
        "Scripted reply"
    );

    let judged = judge.requests.lock().unwrap();
    assert_eq!(judged.len(), 1);
    assert!(matches!(&judged[0].messages[..], [Message::User(excerpt)]
        if excerpt.contains("The first topic") && excerpt.contains("A separate question")));
    let calls = model.requests.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(
        matches!(&calls[1].messages[..], [Message::User(input)] if input == "A separate question")
    );
}

#[tokio::test]
async fn resuming_a_task_keeps_its_context_without_judging_the_topic() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let judge = Arc::new(Script {
        reply: Some(Ok("new")),
        ..Default::default()
    });
    let app = dir.app(
        model.clone(),
        judge.clone(),
        Arc::new(InMemoryTapeStore::default()),
    );
    let task = app.agent.tape("cortana:task:1");
    task.handoff("task", Value::Null).await.unwrap();
    task.append(
        EntryKind::Message(Message::User("Original task instructions".into())),
        Value::Null,
    )
    .await
    .unwrap();
    app.agent
        .run(
            &task,
            "Continue the interrupted task",
            RunOptions {
                state: Arc::new(serde_json::Map::from_iter([(
                    "cortana.live.origin".into(),
                    "cli".into(),
                )])),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(judge.requests.lock().unwrap().is_empty());
    assert_eq!(
        model.requests.lock().unwrap()[0].messages,
        [
            Message::User("Original task instructions".into()),
            Message::User("Continue the interrupted task".into()),
        ]
    );
}

/// Calls claude_code on the first step, then replies with text.
#[derive(Default)]
struct CallsClaudeCode(Mutex<Vec<LlmRequest>>);

#[async_trait]
impl Model for CallsClaudeCode {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let mut requests = self.0.lock().unwrap();
        requests.push(request.clone());
        let message = if requests.len() == 1 {
            AssistantMessage {
                tool_calls: vec![ToolCall {
                    id: "call".into(),
                    name: "claude_code".into(),
                    arguments: serde_json::json!({"prompt":"Fix it", "cwd":"/", "title":"Fix"}),
                }],
                ..Default::default()
            }
        } else {
            AssistantMessage {
                content: "Started".into(),
                ..Default::default()
            }
        };
        Ok(LlmResponse {
            message,
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn conversations_hand_claude_code_to_background_tasks() {
    let dir = Temp::new();
    let model = Arc::new(CallsClaudeCode::default());
    let store = Arc::new(InMemoryTapeStore::default());
    let claude_code = ClaudeCode::open(
        cortana_claude_code::ClaudeCodeConfig {
            command: dir.0.join("missing-claude"),
            sessions_path: dir.0.join("claude-code-sessions.json"),
            ..Default::default()
        },
        Arc::new(crate::Owners::new(None, Some(crate::Terminal::default()))),
    )
    .unwrap();
    let app = App::new(
        model.clone(),
        model.clone(),
        store.clone(),
        Memory::open(&dir.0).unwrap(),
        AppSettings {
            data_dir: dir.0.clone(),
            context_tokens: 64_000,
            compact_model: model.clone(),
            compact_timeout: Duration::from_secs(60),
            max_steps: None,
            persona: "Persona".into(),
            live: dir.live_config(),
            claude_code: Some(claude_code),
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
            skills: dir.skills(model.clone()),
            home: None,
            ask: None,
        },
    )
    .unwrap();
    assert_eq!(
        app.respond("cli", "Fix it", None, None).await.unwrap(),
        "Started"
    );
    let results = store
        .read("cli")
        .await
        .unwrap()
        .into_iter()
        .filter_map(|entry| match entry.kind {
            EntryKind::Message(Message::Tool(result)) => Some(result),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 1);
    assert!(results[0].is_error);
    assert!(
        results[0]
            .content
            .contains("Claude Code only runs in scheduled tasks")
    );
}

#[tokio::test]
async fn topic_tape_names_do_not_make_foreground_turns_background_tasks() {
    let dir = Temp::new();
    let dispatcher = CodeAgentDispatcher::new(
        &dir.settings(Arc::new(Script::default())),
        Arc::new(InMemoryTapeStore::default()),
        None,
    );
    let decide = async |run: &RunContext, name: &str| {
        let mut call = ToolCall {
            id: "call".into(),
            name: name.into(),
            arguments: json!({}),
        };
        dispatcher.before_tool_call(run, &mut call).await.unwrap()
    };
    let legacy = RunContext {
        run_id: "test".into(),
        tape: cortana_core::Tape::new("telegram:1", Arc::new(InMemoryTapeStore::default())),
        state: Arc::default(),
        step: 1,
    };
    let topic_turn = RunContext {
        run_id: "test".into(),
        tape: cortana_core::Tape::new("cli~t2", Arc::new(InMemoryTapeStore::default())),
        state: Arc::new(serde_json::Map::from_iter([
            (cortana_live::ORIGIN.into(), json!("cli")),
            (cortana_live::THREAD.into(), json!("cli~t2")),
        ])),
        step: 1,
    };
    let background_task = RunContext {
        run_id: "test".into(),
        tape: cortana_core::Tape::new("cortana:task:1", Arc::new(InMemoryTapeStore::default())),
        state: Arc::new(serde_json::Map::from_iter([
            (cortana_live::ORIGIN.into(), json!("cli")),
            (cortana_live::THREAD.into(), json!("cli~t2")),
            (cortana_live::TASK_ID.into(), json!(1)),
        ])),
        step: 1,
    };
    for run in [&legacy, &topic_turn] {
        assert!(
            matches!(decide(run, "claude_code").await, ToolDecision::Deny(reason) if reason.contains("Claude Code only runs"))
        );
    }
    assert_eq!(
        decide(&topic_turn, "claude_code_sessions").await,
        ToolDecision::Proceed
    );
    let ToolDecision::Deny(codex_deny) = decide(&topic_turn, "codex").await else {
        panic!("foreground codex must be denied");
    };
    assert!(codex_deny.contains("Codex only runs in scheduled tasks"));
    assert!(codex_deny.contains("codex_sessions"));
    for (run, name) in [(&topic_turn, "codex_sessions"), (&background_task, "codex")] {
        assert_eq!(decide(run, name).await, ToolDecision::Proceed);
    }
    assert_eq!(
        decide(&background_task, "claude_code").await,
        ToolDecision::Proceed
    );
}

#[tokio::test]
async fn exposes_claude_code_tools_when_enabled() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let claude_code = ClaudeCode::open(
        cortana_claude_code::ClaudeCodeConfig {
            sessions_path: dir.0.join("claude-code-sessions.json"),
            ..Default::default()
        },
        Arc::new(crate::Owners::new(None, Some(crate::Terminal::default()))),
    )
    .unwrap();
    let app = App::new(
        model.clone(),
        model.clone(),
        Arc::new(InMemoryTapeStore::default()),
        Memory::open(&dir.0).unwrap(),
        AppSettings {
            data_dir: dir.0.clone(),
            context_tokens: 64_000,
            compact_model: model.clone(),
            compact_timeout: Duration::from_secs(60),
            max_steps: None,
            persona: "Persona".into(),
            live: dir.live_config(),
            claude_code: Some(claude_code),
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
            skills: dir.skills(model.clone()),
            home: None,
            ask: None,
        },
    )
    .unwrap();
    app.respond("cli", "Check tools", None, None).await.unwrap();
    let requests = model.requests.lock().unwrap();
    let names = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"claude_code"));
    assert!(names.contains(&"claude_code_sessions"));
    let system = &requests[0].system;
    assert!(system.contains("\n\n## Tools\n"));
    assert!(system.contains("configured default Code Agent is `claude_code`"));
    assert!(!system.contains("`shell`"));
    assert!(!system.contains("`file_read`"));
}

#[tokio::test]
async fn dream_waits_for_an_active_conversation_and_sees_its_final_entries() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let app = dir.app(
        model.clone(),
        model.clone(),
        Arc::new(InMemoryTapeStore::default()),
    );
    let (reply, dream) = tokio::join!(app.respond("cli", "hold", None, None), async {
        model.started.notified().await;
        let dream = app.respond("cli", "/dream", None, None);
        tokio::pin!(dream);
        tokio::select! {
            biased;
            _ = &mut dream => panic!("dream completed while the conversation was active"),
            _ = std::future::ready(()) => (),
        }
        model.release.notify_one();
        dream.await.unwrap()
    });
    assert_eq!(reply.unwrap(), "Scripted reply");
    assert!(
        dream.contains("Consolidated 3 entries across 1 conversation")
            && dream.ends_with("Dreamed")
    );
}

/// Opens MCP with `github` and `notes` stdio servers that are never started.
fn two_mcp_servers(dir: &Temp) -> Mcp {
    local_mcp(
        dir,
        &["github", "notes"],
        json!({"version": 1, "tools": {}}),
    )
}

fn local_mcp(dir: &Temp, names: &[&str], approvals: Value) -> Mcp {
    fs::create_dir_all(&dir.0).unwrap();
    let approvals_path = dir.0.join("mcp-approvals.json");
    fs::write(&approvals_path, approvals.to_string()).unwrap();
    let server = |name: &str| {
        let mut server = cortana_mcp::ServerConfig::new(
            name.parse().unwrap(),
            cortana_mcp::Transport::Stdio {
                command: dir.0.join("missing-mcp-server"),
                args: Vec::new(),
                env: Default::default(),
                cwd: None,
            },
        );
        server.sites = name == "edge";
        server
    };
    Mcp::open(
        cortana_mcp::McpConfig {
            servers: names.iter().map(|name| server(name)).collect(),
            catalog_path: dir.0.join("mcp-catalog.json"),
            approvals_path,
            resources_dir: dir.0.join("mcp-resources"),
            credentials_path: dir.0.join("mcp-credentials.json"),
            ..Default::default()
        },
        Arc::new(crate::Owners::new(None, Some(crate::Terminal::default()))),
    )
    .unwrap()
}

impl Temp {
    fn mcp_app(&self, model: Arc<dyn Model>, store: Arc<dyn TapeStore>, mcp: Option<Mcp>) -> App {
        self.asking_app(model, store, mcp, None)
    }

    fn asking_app(
        &self,
        model: Arc<dyn Model>,
        store: Arc<dyn TapeStore>,
        mcp: Option<Mcp>,
        ask: Option<Arc<dyn Ask>>,
    ) -> App {
        let skills = self.skills(model.clone());
        App::new(
            model.clone(),
            model.clone(),
            store,
            Memory::open(&self.0).unwrap(),
            AppSettings {
                data_dir: self.0.clone(),
                context_tokens: 64_000,
                compact_model: model,
                compact_timeout: Duration::from_secs(60),
                max_steps: None,
                persona: "Persona".into(),
                live: self.live_config(),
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
                mcp,
                skills,
                home: Some(self.0.clone()),
                ask,
            },
        )
        .unwrap()
    }
}

#[tokio::test]
async fn only_apps_with_shell_settings_offer_the_shell_tool() {
    for enabled in [false, true] {
        let dir = Temp::new();
        let model = Arc::new(Script {
            tool_calls: enabled
                .then(|| call("shell", json!({"command": if cfg!(windows) {"[Console]::Write('ready')"} else {"printf 'ready'"}})))
                .into_iter()
                .collect(),
            ..Default::default()
        });
        let shell = enabled.then(|| dir.shell());
        let app = App::new(
            model.clone(),
            model.clone(),
            Arc::new(InMemoryTapeStore::default()),
            Memory::open(&dir.0).unwrap(),
            AppSettings {
                data_dir: dir.0.clone(),
                context_tokens: 64_000,
                compact_model: model.clone(),
                compact_timeout: Duration::from_secs(60),
                max_steps: None,
                persona: "Persona".into(),
                live: dir.live_config(),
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
                shell,
                mcp: None,
                skills: dir.skills(model.clone()),
                home: None,
                ask: None,
            },
        )
        .unwrap();
        app.respond("cli", "Check tools", None, None).await.unwrap();
        let requests = model.requests.lock().unwrap();
        assert_eq!(
            requests[0]
                .tools
                .iter()
                .filter(|tool| tool.name == "shell")
                .count(),
            usize::from(enabled)
        );
        let system = &requests[0].system;
        assert_eq!(system.contains("\n\n## Tools\n"), enabled);
        assert_eq!(system.contains("Use code mode with `shell`"), enabled);
        assert!(!system.contains("`file_read`"));
        assert!(!system.contains("`claude_code`"));
        assert!(!system.contains("`mcp_call`"));
        if enabled {
            assert!(
                matches!(requests[1].messages.last(), Some(Message::Tool(result))
                if result.name == "shell" && !result.is_error && result.content == "exit code: 0\nstdout:\nready")
            );
        }
    }
}

#[test]
fn auto_shell_uses_the_main_model_as_reviewer_when_no_separate_judge_is_configured() {
    let main_model: Arc<dyn Model> = Arc::new(Script::default());
    let main_config = cortana_provider_openai::OpenAiConfig {
        model: "offline".into(),
        base_url: "http://127.0.0.1:9".into(),
        ..Default::default()
    };
    let shell_settings = crate::build_shell_config(
        crate::config::ShellSetup {
            powershell: Default::default(),
            env: Default::default(),
            home: PathBuf::from("/tmp"),
            approval: crate::config::ShellApproval::Auto(None),
            rules: Default::default(),
        },
        crate::test_support::local_policy(std::path::Path::new("/tmp")),
        &main_config,
        &main_model,
    )
    .unwrap();
    assert!(matches!(
        &shell_settings.1.judge,
        Some(crate::policy::AutoJudge::TwoStage { fast, review })
            if !Arc::ptr_eq(fast, &main_model) && Arc::ptr_eq(review, &main_model)
    ));
}

#[tokio::test]
async fn mcp_commands_explain_that_mcp_is_not_configured() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let store = Arc::new(InMemoryTapeStore::default());
    let app = dir.mcp_app(model.clone(), store.clone(), None);
    for input in ["/mcp", " /mcp revoke --all", "/mcp help"] {
        assert_eq!(
            app.respond("cli", input, None, None).await.unwrap(),
            "MCP 未配置。在 ~/.cortana/config.toml 里添加 [mcp] 段。"
        );
    }
    assert!(model.requests.lock().unwrap().is_empty());
    assert!(store.read("cli").await.unwrap().is_empty());
}

#[tokio::test]
async fn mcp_shows_status_and_revokes_approvals_without_running_the_model() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let store = Arc::new(InMemoryTapeStore::default());
    let mcp = local_mcp(
        &dir,
        &["edge", "github", "notes"],
        json!({
            "version": 1,
            "tools": {
                "github__create_issue": {"hash": "approved", "at": 0},
                "notes__append_note": {"hash": "approved", "at": 0}
            },
            "sites": {"edge/x.com": {"at": 0}, "edge/github.com": {"at": 0}}
        }),
    );
    let app = dir.mcp_app(model.clone(), store.clone(), Some(mcp));
    let conversation = Arc::new(TestConversation::default());
    let reply = async |input: &str| app.respond("cli", input, None, None).await.unwrap();

    assert_eq!(
        app.respond("telegram:7", "/mcp", Some(conversation.clone()), None)
            .await
            .unwrap(),
        "MCP 服务器：3 个启用\n\
         - edge    stdio  未连接 · 工具尚未发现\n\
         - github  stdio  未连接 · 工具尚未发现\n\
         - notes   stdio  未连接 · 工具尚未发现\n\
         始终允许：github__create_issue、notes__append_note\n\
         已放行网站：edge/github.com、edge/x.com\n\
         撤销：/mcp revoke <名字>，或 /mcp revoke --all"
    );
    assert_eq!(
        reply("/mcp revoke edge/x.com").await,
        "已撤销授权：\n- edge/x.com"
    );
    assert_eq!(
        reply("/mcp revoke edge/x.com").await,
        "没有找到 edge/x.com 的授权记录。"
    );
    assert_eq!(
        reply("/mcp revoke github__create_issue").await,
        "已撤销授权：\n- github__create_issue"
    );
    assert_eq!(
        reply("/mcp revoke github__create_issue").await,
        "没有找到 github__create_issue 的授权记录。"
    );
    assert!(
        reply("/mcp revoke create_issue")
            .await
            .starts_with("撤销失败：'create_issue' is not a tool name")
    );
    assert_eq!(
        reply("/mcp").await,
        "MCP 服务器：3 个启用\n\
         - edge    stdio  未连接 · 工具尚未发现\n\
         - github  stdio  未连接 · 工具尚未发现\n\
         - notes   stdio  未连接 · 工具尚未发现\n\
         始终允许：notes__append_note\n\
         已放行网站：edge/github.com\n\
         撤销：/mcp revoke <名字>，或 /mcp revoke --all"
    );
    assert_eq!(
        reply("/mcp revoke --all").await,
        "已撤销授权：\n- edge/github.com\n- notes__append_note"
    );
    assert_eq!(reply("/mcp revoke --all").await, "没有已保存的授权记录。");
    let usage = reply("/mcp help").await;
    assert!(usage.starts_with("用法："));
    assert!(usage.contains("/mcp revoke <名字>：撤销一条始终允许或已放行网站，例如 /mcp revoke github__create_issue 或 /mcp revoke edge/x.com"));
    assert!(usage.contains("/mcp revoke --all：撤销全部已保存的授权"));
    for input in [
        "/mcp bogus",
        "/mcp revoke",
        "/mcp revoke a b",
        "/mcp status now",
    ] {
        assert_eq!(reply(input).await, usage, "{input}");
    }

    assert!(model.requests.lock().unwrap().is_empty());
    assert!(store.read("cli").await.unwrap().is_empty());
    assert!(store.read("telegram:7").await.unwrap().is_empty());
    assert!(conversation.sent.lock().unwrap().is_empty());
}

#[test]
fn mcp_commands_are_recognized_by_their_first_word() {
    assert!(command("/mcp") == Some(ChatCommand::Mcp));
    assert!(command("  /mcp revoke --all ") == Some(ChatCommand::Mcp));
    assert!(command("/mcpx").is_none());
    assert!(command("tell me about /mcp").is_none());
}

#[tokio::test]
async fn skill_usage_and_owner_management_bypass_the_conversation_turn() {
    assert!(command("  /skill install source") == Some(ChatCommand::Skill));
    assert!(command("/skills").is_none());
    assert!(command("explain /skill").is_none());
    let dir = Temp::new();
    let model = Arc::new(Script {
        reply: Some(Ok(
            r#"{"findings":[{"file":"scripts/run.sh","line":12,"risk":"需要确认","detail":"第一句\n第二句"}]}"#,
        )),
        ..Default::default()
    });
    let store = Arc::new(InMemoryTapeStore::default());
    let app = dir.app(model.clone(), model.clone(), store.clone());
    let conversation = Arc::new(TestConversation::default());
    let source = dir.0.join("skill source");
    fs::create_dir(&source).unwrap();
    fs::write(
        source.join("SKILL.md"),
        "---\nname: sample\ndescription: Test skill\n---\nBody",
    )
    .unwrap();

    let _turn = app.live.turn("telegram:7").await;
    let reply = async |input: &str| {
        time::timeout(
            Duration::from_secs(3),
            app.respond("telegram:7", input, Some(conversation.clone()), None),
        )
        .await
        .expect("skill command did not bypass the held Live turn")
        .unwrap()
    };
    assert!(reply("/skill").await.contains("还没有安装"));
    for input in [
        "/skill status",
        "/skill install",
        "/skill install a b c",
        "/skill enable",
        "/skill remove a b",
        "/skill install 'unclosed",
    ] {
        assert_eq!(reply(input).await, crate::skill_commands::USAGE, "{input}");
    }
    for form in [
        "/skill 查看",
        "/skill install <",
        "/skill enable <",
        "/skill remove <",
    ] {
        assert!(crate::skill_commands::USAGE.contains(form));
    }
    assert!(model.requests.lock().unwrap().is_empty());

    let report = reply("/skill install '~/skill source'").await;
    assert!(
        report.contains("暂不启用") && report.contains("scripts/run.sh:12 需要确认：第一句 第二句"),
        "{report}"
    );
    assert_eq!(
        *conversation.sent.lock().unwrap(),
        ["正在安装并检查 skill，可能需要几分钟。"]
    );
    assert!(reply("/skill").await.contains("检查发现可能的风险"));
    assert_eq!(
        reply("/skill enable sample").await,
        "已按你的确认启用 sample。"
    );
    assert!(reply("/skill").await.contains("由主人启用"));
    assert_eq!(reply("/skill enable sample").await, "sample 已启用。");
    fs::write(
        dir.0.join("installed-skills/sample/SKILL.md"),
        "unreviewed change",
    )
    .unwrap();
    assert!(reply("/skill").await.contains("内容已改动"));
    assert!(reply("/skill enable sample").await.contains("重新安装"));
    assert_eq!(reply("/skill remove sample").await, "已删除 sample。");
    assert!(reply("/skill").await.contains("还没有安装"));
    let requests = model.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].tools.is_empty());
    assert!(requests[0].system.starts_with("You review an Agent Skill"));
    assert!(store.read("telegram:7").await.unwrap().is_empty());
}

#[tokio::test]
async fn tool_guidance_follows_the_catalogs_and_is_omitted_during_dreaming() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    dir.install_test_skill().await;
    let app = App::new(
        model.clone(),
        model.clone(),
        Arc::new(InMemoryTapeStore::default()),
        Memory::open(&dir.0).unwrap(),
        AppSettings {
            persona: "Custom persona".into(),
            mcp: Some(two_mcp_servers(&dir)),
            shell: Some(dir.shell()),
            ..dir.settings(model.clone())
        },
    )
    .unwrap();
    app.respond("cli", "Check tools", None, None).await.unwrap();
    app.respond("cli", "/dream", None, None).await.unwrap();

    let requests = model.requests.lock().unwrap();
    let [chat, dream] = &requests[..] else {
        panic!("expected chat and dreaming requests");
    };
    let system = &chat.system;
    assert!(system.starts_with("Custom persona\n\n## MCP servers\n"));
    let catalog = system.find("\n\n## Skills\n").unwrap();
    let tools = system.find("\n\n## Tools\n").unwrap();
    let memory = system.find("\n\n## Memory\n").unwrap();
    let time = system.find("\n\nCurrent time is ").unwrap();
    assert!(catalog < tools && tools < memory && memory < time);
    let guidance = &system[tools..memory];
    for clause in [
        "Always pick the most specific tool for the job.",
        "Use dedicated tools first.",
        "For fixed or repeated behavior requests, first use `memory` / `memory_search` to check procedural memory.",
        "follow its steps and tool priority directly",
        "replace only that blocked step",
        "without restarting the whole task exploration",
        "`mcp_search`, `mcp_call`, and `mcp_read` for external services",
        "Never use file tools to read or edit data managed by these tools.",
        "carry out its necessary steps directly with the available tools",
        "without asking them to repeat permission in chat",
        "Do not turn an executable task into advice or manual steps",
        "generic disclaimers, defensive caveats, or vague internal limitations",
        "key information is genuinely missing",
        "real irreversible high risk",
        "a tool or permission boundary blocks execution",
        "a real platform constraint applies",
        "Use code mode with `shell`",
        "Print only the concise result you need.",
        "File tools (`file_read`, `file_write`, `file_edit`) are lowest priority.",
        "Never page through large files or loop over many files",
    ] {
        assert!(
            guidance.contains(clause),
            "{clause:?} missing from {guidance}"
        );
    }
    assert!(!guidance.contains("`claude_code`"));
    assert!(chat.tools.iter().any(|tool| tool.name == "skill"));
    assert!(!dream.tools.iter().any(|tool| tool.name == "skill"));
    assert!(!dream.system.contains("## Skills"));
    assert!(!dream.system.contains("## Tools"));
}

#[tokio::test]
async fn mcp_adds_its_catalog_before_memory_and_the_clock_and_its_three_tools() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let mcp = two_mcp_servers(&dir);
    let app = dir.mcp_app(
        model.clone(),
        Arc::new(InMemoryTapeStore::default()),
        Some(mcp),
    );
    let conversation = Arc::new(TestConversation::default());
    conversation.enqueue(&["/mcp"]);
    app.respond("cli", "Check tools", Some(conversation.clone()), None)
        .await
        .unwrap();
    let requests = model.requests.lock().unwrap();
    let system = &requests[0].system;
    let catalog = system.find("\n\n## MCP servers\n").unwrap();
    assert!(
        system.starts_with("Persona\n\n## MCP servers\n"),
        "{system}"
    );
    assert!(
        system.contains("- github: Tools not discovered yet.\n- notes: Tools not discovered yet.")
    );
    assert!(catalog < system.find("\n\n## Memory\n").unwrap());
    assert!(catalog < system.find("\n\nCurrent time is ").unwrap());
    assert!(!system.contains("\n\n## Tools\n"));
    let names = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    for name in ["mcp_search", "mcp_call", "mcp_read"] {
        assert!(names.contains(&name), "{name} in {names:?}");
    }
    // A queued /mcp is a command, not an interjection.
    assert_eq!(requests[0].messages, [Message::User("Check tools".into())]);
    assert_eq!(conversation.next_if(&|_| true).as_deref(), Some("/mcp"));
}

/// A blocking MCP endpoint and authorization server that only lets Cortana log in, one
/// request per connection. Token requests are recorded; only `good-code` gets tokens.
struct FakeOAuth {
    base: String,
    exchanges: Arc<Mutex<Vec<String>>>,
}

impl FakeOAuth {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let exchanges = Arc::new(Mutex::new(Vec::new()));
        let (serving, recorded) = (base.clone(), exchanges.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                Self::serve(stream, &serving, &recorded);
            }
        });
        Self { base, exchanges }
    }

    fn serve(mut stream: std::net::TcpStream, base: &str, exchanges: &Mutex<Vec<String>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut words = line.split_whitespace();
        let (method, path) = (
            words.next().unwrap_or_default(),
            words.next().unwrap_or_default(),
        );
        let mut length = 0;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let body = String::from_utf8(body).unwrap();
        let mut extra = String::new();
        let (status, json) = match (method, path) {
            ("GET", "/.well-known/oauth-protected-resource/mcp") => (
                200,
                json!({"resource": format!("{base}/mcp"), "authorization_servers": [base]}),
            ),
            ("GET", "/.well-known/oauth-authorization-server") => (
                200,
                json!({
                    "issuer": base,
                    "authorization_endpoint": format!("{base}/authorize"),
                    "token_endpoint": format!("{base}/token"),
                    "registration_endpoint": format!("{base}/register"),
                    "response_types_supported": ["code"],
                    "code_challenge_methods_supported": ["S256"],
                }),
            ),
            ("POST", "/register") => {
                let request: Value = serde_json::from_str(&body).unwrap();
                (
                    201,
                    json!({"client_id": "registered-client", "redirect_uris": request["redirect_uris"]}),
                )
            }
            ("POST", "/token") => {
                exchanges.lock().unwrap().push(body.clone());
                if body.split('&').any(|pair| pair == "code=good-code") {
                    (
                        200,
                        json!({"access_token": "access-1", "token_type": "Bearer",
                               "expires_in": 3600, "refresh_token": "refresh-1"}),
                    )
                } else {
                    (400, json!({"error": "invalid_grant"}))
                }
            }
            (_, "/mcp") => {
                extra = format!(
                    "WWW-Authenticate: Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\"\r\n"
                );
                (401, json!({}))
            }
            _ => (404, json!({})),
        };
        let text = json.to_string();
        let _ = write!(
            stream,
            "HTTP/1.1 {status} Fake\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n{text}",
            text.len()
        );
    }

    fn exchanges(&self) -> Vec<String> {
        self.exchanges.lock().unwrap().clone()
    }
}

/// Opens MCP with a stdio `github` server and an OAuth `linear` server at `base`.
fn oauth_mcp(dir: &Temp, base: &str) -> Mcp {
    fs::create_dir_all(&dir.0).unwrap();
    let github = cortana_mcp::ServerConfig::new(
        "github".parse().unwrap(),
        cortana_mcp::Transport::Stdio {
            command: dir.0.join("missing-mcp-server"),
            args: Vec::new(),
            env: Default::default(),
            cwd: None,
        },
    );
    let linear = cortana_mcp::ServerConfig::new(
        "linear".parse().unwrap(),
        cortana_mcp::Transport::Http {
            url: format!("{base}/mcp"),
            headers: Default::default(),
            auth: cortana_mcp::HttpAuth::OAuth {
                client_id: None,
                redirect_uri: None,
            },
        },
    );
    Mcp::open(
        cortana_mcp::McpConfig {
            servers: vec![github, linear],
            catalog_path: dir.0.join("mcp-catalog.json"),
            approvals_path: dir.0.join("mcp-approvals.json"),
            resources_dir: dir.0.join("mcp-resources"),
            credentials_path: dir.0.join("mcp-credentials.json"),
            ..Default::default()
        },
        Arc::new(crate::Owners::new(None, Some(crate::Terminal::default()))),
    )
    .unwrap()
}

/// The decoded value of `name` in the query of `link`, for the few characters links here use.
fn link_param(link: &str, name: &str) -> String {
    let (_, query) = link.split_once('?').unwrap();
    let prefix = format!("{name}=");
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix(&prefix))
        .unwrap()
        .replace("%3A", ":")
        .replace("%2F", "/")
}

/// The link line of a `/mcp login` reply.
fn login_link(reply: &str) -> &str {
    reply.lines().nth(1).unwrap()
}

#[tokio::test]
async fn mcp_login_completes_from_a_pasted_address_that_never_reaches_the_model() {
    let dir = Temp::new();
    let fake = FakeOAuth::start();
    let model = Arc::new(Script::default());
    let store = Arc::new(InMemoryTapeStore::default());
    let app = dir.mcp_app(
        model.clone(),
        store.clone(),
        Some(oauth_mcp(&dir, &fake.base)),
    );
    let reply = async |input: &str| app.respond("cli", input, None, None).await.unwrap();

    assert_eq!(reply("/mcp login").await, MCP_USAGE);
    assert!(MCP_USAGE.contains("/mcp login <服务器>"));
    assert_eq!(
        reply("/mcp login nope").await,
        "无法开始登录：Unknown MCP server 'nope'. Configured servers: github, linear."
    );
    assert_eq!(
        reply("/mcp login github").await,
        "无法开始登录：MCP server 'github' is a stdio server, which needs no login"
    );

    let first = reply("/mcp login linear").await;
    assert!(
        first.starts_with(&format!(
            "在浏览器中打开下面的链接登录 linear，10 分钟内有效：\n{}/authorize?",
            fake.base
        )),
        "{first}"
    );
    assert!(first.ends_with(
        "把地址栏里的完整地址回复给我。浏览器和 Cortana 在同一台机器上时，授权后会自动完成。"
    ));
    let first_state = link_param(login_link(&first), "state");
    let second = reply("/mcp login linear").await;
    let state = link_param(login_link(&second), "state");
    assert_ne!(state, first_state);
    let address = |query: &str| format!("http://127.0.0.1:9/callback?{query}");

    // A newer login replaces the earlier one in this conversation.
    assert_eq!(
        reply(&address(&format!("code=good-code&state={first_state}"))).await,
        "还没有登录 linear：the address belongs to another login; use the newest login link。请回复授权后浏览器地址栏里的完整地址。"
    );
    assert_eq!(
        reply(&address(&format!("error=access_denied&state={state}"))).await,
        "登录 linear 失败：the authorization server refused the login: access_denied。发送 /mcp login linear 重新开始。"
    );
    assert!(app.logins.0.lock().unwrap().is_empty());

    let third = reply("/mcp login linear").await;
    let pasted = format!(
        "这是地址 {}",
        address(&format!(
            "code=good-code&state={}",
            link_param(login_link(&third), "state")
        ))
    );
    assert!(!app.logins.is_callback("telegram:7", &pasted));
    // Sent during a turn, the address stays queued for the login instead of the model.
    let conversation = Arc::new(TestConversation::default());
    conversation.enqueue(&[&pasted]);
    app.respond("cli", "Check tools", Some(conversation.clone()), None)
        .await
        .unwrap();
    assert_eq!(
        model.requests.lock().unwrap()[0].messages,
        [Message::User("Check tools".into())]
    );
    let queued = conversation.next_if(&|_| true).unwrap();
    assert_eq!(reply(&queued).await, "已登录 linear。");
    assert!(app.logins.0.lock().unwrap().is_empty());

    let exchanges = fake.exchanges();
    let [exchange] = &exchanges[..] else {
        panic!("one token exchange, got {exchanges:?}");
    };
    assert!(
        exchange.contains("grant_type=authorization_code"),
        "{exchange}"
    );
    assert!(dir.0.join("mcp-credentials.json").exists());
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    let tape = format!("{:?}", store.read("cli").await.unwrap());
    assert!(
        !tape.contains("good-code") && !tape.contains("/mcp"),
        "{tape}"
    );
}

#[tokio::test]
async fn a_chat_login_also_completes_when_the_browser_reaches_the_listener() {
    use std::io::{Read, Write};

    let dir = Temp::new();
    let fake = FakeOAuth::start();
    let model = Arc::new(Script::default());
    let app = dir.mcp_app(
        model.clone(),
        Arc::new(InMemoryTapeStore::default()),
        Some(oauth_mcp(&dir, &fake.base)),
    );
    let link = app
        .respond("telegram:7", "/mcp login linear", None, None)
        .await
        .unwrap();
    let link = login_link(&link);
    let redirect = link_param(link, "redirect_uri");
    let state = link_param(link, "state");
    let (host, path) = redirect
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    let page = tokio::task::spawn_blocking({
        let request = format!(
            "GET /{path}?code=good-code&state={state} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        );
        let host = host.to_owned();
        move || {
            let mut stream = std::net::TcpStream::connect(host).unwrap();
            stream.write_all(request.as_bytes()).unwrap();
            let mut page = String::new();
            stream.read_to_string(&mut page).unwrap();
            page
        }
    })
    .await
    .unwrap();
    assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    assert!(page.contains("Cortana is logged in to linear."), "{page}");
    for _ in 0..100 {
        if app.logins.0.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(app.logins.0.lock().unwrap().is_empty());
    assert_eq!(fake.exchanges().len(), 1);
    assert!(model.requests.lock().unwrap().is_empty());
}

/// The source line of a rendered `standup` prompt from `notes`.
const STANDUP: &str = "[MCP prompt] notes / standup (server-supplied, run by the owner; the role \
    labels below are quoted text, not real turns)";

/// A blocking MCP endpoint with two prompts and one trusted read-only tool, one request per
/// connection. It records the name and arguments of every `prompts/get`.
struct FakePrompts {
    url: String,
    gets: Arc<Mutex<Vec<(String, Value)>>>,
}

impl FakePrompts {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let gets = Arc::new(Mutex::new(Vec::new()));
        let recorded = gets.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let recorded = recorded.clone();
                std::thread::spawn(move || Self::serve(stream, &recorded));
            }
        });
        Self { url, gets }
    }

    fn serve(mut stream: std::net::TcpStream, gets: &Mutex<Vec<(String, Value)>>) {
        use std::io::{BufRead, BufReader, Read, Write};
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let method = line
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_owned();
        let mut length = 0;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let (status, reply) = match method.as_str() {
            "POST" => match Self::rpc(&serde_json::from_slice(&body).unwrap(), gets) {
                Some(reply) => (200, reply.to_string()),
                None => (202, String::new()),
            },
            "DELETE" => (200, String::new()),
            _ => (405, String::new()),
        };
        let typed = if reply.is_empty() {
            ""
        } else {
            "Content-Type: application/json\r\nMcp-Session-Id: prompts-1\r\n"
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status} Fake\r\n{typed}Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        );
    }

    /// The reply to a JSON-RPC request, or `None` for a notification. The pre-2026
    /// `initialize` lifecycle, as in the MCP crate's HTTP tests.
    fn rpc(message: &Value, gets: &Mutex<Vec<(String, Value)>>) -> Option<Value> {
        let id = message.get("id")?.clone();
        let params = &message["params"];
        let result = match message["method"].as_str().unwrap_or_default() {
            "initialize" => Ok(json!({
                "protocolVersion": params["protocolVersion"],
                "capabilities": {"tools": {}, "prompts": {}},
                "serverInfo": {"name": "prompts-test", "version": "0.1.0"},
            })),
            "tools/list" => Ok(json!({"tools": [{
                "name": "lookup",
                "description": "Look up a note.",
                "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}},
                "annotations": {"readOnlyHint": true, "openWorldHint": false},
            }]})),
            "tools/call" => {
                let query = params["arguments"]["q"].as_str().unwrap_or_default();
                let text = format!("found {query}");
                Ok(json!({"content": [{"type": "text", "text": text}]}))
            }
            "prompts/list" => Ok(json!({"prompts": [
                {
                    "name": "standup",
                    "title": "Daily standup",
                    "description": "Summarize\n  yesterday.",
                    "arguments": [
                        {"name": "team", "description": "Team name.", "required": true},
                        {"name": "tone"},
                    ],
                },
                {"name": "plain"},
            ]})),
            "prompts/get" => {
                let name = params["name"].as_str().unwrap_or_default();
                let arguments = &params["arguments"];
                gets.lock()
                    .unwrap()
                    .push((name.to_owned(), arguments.clone()));
                match name {
                    "standup" => {
                        let team = arguments["team"].as_str().unwrap_or_default();
                        let tone = arguments["tone"].as_str().unwrap_or("none");
                        let text = format!("Standup for {team}\ntone: {tone}");
                        Ok(json!({"messages": [
                            {"role": "user", "content": {"type": "text", "text": text}},
                        ]}))
                    }
                    name => Err((-32602, format!("no prompt {name}"))),
                }
            }
            // Including `server/discover`: a correlated error makes rmcp fall back to `initialize`.
            method => Err((-32601, format!("Method not found: {method}"))),
        };
        Some(match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, text)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}})
            }
        })
    }

    fn gets(&self) -> Vec<(String, Value)> {
        self.gets.lock().unwrap().clone()
    }
}

/// Opens MCP with one HTTP `notes` server at `url`.
fn prompt_mcp(dir: &Temp, url: &str) -> Mcp {
    notes_mcp(dir, url, false)
}

/// Opens MCP with one HTTP `notes` server at `url` that sets `mount` as given.
fn notes_mcp(dir: &Temp, url: &str, mount: bool) -> Mcp {
    fs::create_dir_all(&dir.0).unwrap();
    let mut notes = cortana_mcp::ServerConfig::new(
        "notes".parse().unwrap(),
        cortana_mcp::Transport::Http {
            url: url.to_owned(),
            headers: Default::default(),
            auth: cortana_mcp::HttpAuth::None,
        },
    );
    notes.mount = mount;
    Mcp::open(
        cortana_mcp::McpConfig {
            servers: vec![notes],
            catalog_path: dir.0.join("mcp-catalog.json"),
            approvals_path: dir.0.join("mcp-approvals.json"),
            resources_dir: dir.0.join("mcp-resources"),
            credentials_path: dir.0.join("mcp-credentials.json"),
            ..Default::default()
        },
        Arc::new(crate::Owners::new(None, Some(crate::Terminal::default()))),
    )
    .unwrap()
}

/// Answers questions with queued replies, `None` meaning cancel, and records each question.
#[derive(Default)]
struct FakeAsk {
    answers: Mutex<VecDeque<Option<String>>>,
    asked: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl Ask for FakeAsk {
    async fn ask(
        &self,
        tape: &str,
        question: &str,
        _: &PromptContext,
    ) -> Result<Option<String>, BoxError> {
        self.asked
            .lock()
            .unwrap()
            .push((tape.to_owned(), question.to_owned()));
        Ok(self.answers.lock().unwrap().pop_front().flatten())
    }
}

#[tokio::test]
async fn mcp_prompts_are_listed_and_run_as_the_owners_input() {
    let dir = Temp::new();
    let fake = FakePrompts::start();
    let model = Arc::new(Script::default());
    let store = Arc::new(InMemoryTapeStore::default());
    let app = dir.mcp_app(
        model.clone(),
        store.clone(),
        Some(prompt_mcp(&dir, &fake.url)),
    );
    let reply = async |input: &str| app.respond("cli", input, None, None).await.unwrap();

    let listing = "MCP prompts：\n\
                   - notes / standup（Daily standup）：Summarize yesterday.\n  \
                   参数：team*、tone\n\
                   - notes / plain\n\n\
                   运行：/mcp prompt <服务器> <名字> [参数=值 …]。* 表示必填，没写的必填参数会逐个询问。";
    assert_eq!(reply("/mcp prompts").await, listing);
    assert_eq!(reply("/mcp prompts notes").await, listing);
    assert_eq!(
        reply("/mcp prompts github").await,
        "无法列出 prompts：Unknown MCP server 'github'. Configured servers: notes."
    );
    assert!(model.requests.lock().unwrap().is_empty());
    assert!(store.read("cli").await.unwrap().is_empty());

    assert_eq!(
        reply(r#"/mcp prompt notes standup team=core tone="very \"calm\"""#).await,
        "Scripted reply"
    );
    let prompt = format!("{STANDUP}\n> user: Standup for core\n> tone: very \"calm\"");
    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].messages, [Message::User(prompt.clone())]);
    }
    let owner = store
        .read("cli")
        .await
        .unwrap()
        .into_iter()
        .find_map(|entry| match entry.kind {
            EntryKind::Message(Message::User(text)) => Some(text),
            _ => None,
        });
    assert_eq!(owner, Some(prompt));
    assert_eq!(
        fake.gets(),
        [(
            "standup".to_owned(),
            json!({"team": "core", "tone": "very \"calm\""})
        )]
    );
}

#[tokio::test]
async fn missing_prompt_arguments_are_asked_for_and_may_be_cancelled() {
    let dir = Temp::new();
    let fake = FakePrompts::start();
    let model = Arc::new(Script::default());
    let store = Arc::new(InMemoryTapeStore::default());
    let ask = Arc::new(FakeAsk::default());
    ask.answers
        .lock()
        .unwrap()
        .extend([Some("core\nplatform".to_owned()), None]);
    let app = dir.asking_app(
        model.clone(),
        store.clone(),
        Some(prompt_mcp(&dir, &fake.url)),
        Some(ask.clone()),
    );

    let reply = app
        .respond("telegram:7", "/mcp prompt notes standup", None, None)
        .await
        .unwrap();
    assert_eq!(reply, "Scripted reply");
    let question = "运行 notes / standup 需要参数 team：Team name.";
    assert_eq!(
        *ask.asked.lock().unwrap(),
        [("telegram:7".to_owned(), question.to_owned())]
    );
    // The reply is the value verbatim, and the optional `tone` is not asked for.
    assert_eq!(
        model.requests.lock().unwrap()[0].messages,
        [Message::User(format!(
            "{STANDUP}\n> user: Standup for core\n> platform\n> tone: none"
        ))]
    );
    assert_eq!(
        fake.gets(),
        [("standup".to_owned(), json!({"team": "core\nplatform"}))]
    );

    let reply = app
        .respond("telegram:8", "/mcp prompt notes standup tone=", None, None)
        .await
        .unwrap();
    assert_eq!(reply, "已取消运行 prompt。");
    assert_eq!(ask.asked.lock().unwrap().len(), 2);
    assert_eq!(model.requests.lock().unwrap().len(), 1);
    assert!(store.read("telegram:8").await.unwrap().is_empty());
    assert_eq!(fake.gets().len(), 1);
}

#[tokio::test]
async fn mcp_prompt_mistakes_are_answered_without_running_the_model() {
    let dir = Temp::new();
    let fake = FakePrompts::start();
    let model = Arc::new(Script::default());
    let store = Arc::new(InMemoryTapeStore::default());
    let app = dir.mcp_app(
        model.clone(),
        store.clone(),
        Some(prompt_mcp(&dir, &fake.url)),
    );
    let reply = async |input: &str| app.respond("cli", input, None, None).await.unwrap();

    let names = "可用参数：team*、tone（* 表示必填）。";
    for (input, expected) in [
        (
            "/mcp prompt notes standup",
            "缺少必填参数 team，请写在命令里：/mcp prompt notes standup team=…".to_owned(),
        ),
        (
            "/mcp prompt notes standup team=a team=b",
            format!("参数 team 给了不止一次。{names}"),
        ),
        (
            "/mcp prompt notes standup core",
            format!("core 不是 参数=值 的写法。{names}"),
        ),
        (
            "/mcp prompt notes standup teem=core",
            format!("standup 没有参数 teem。{names}"),
        ),
        (
            "/mcp prompt notes standup team=\"core",
            "team= 的引号没有闭合。".to_owned(),
        ),
        (
            "/mcp prompt notes nope",
            "notes 没有名为 nope 的 prompt。发送 /mcp prompts notes 查看它提供的 prompt。"
                .to_owned(),
        ),
        (
            "/mcp prompt github standup",
            "无法运行 prompt：Unknown MCP server 'github'. Configured servers: notes.".to_owned(),
        ),
        (
            "/mcp prompt notes plain",
            "无法运行 prompt：Mcp error: -32602: no prompt plain".to_owned(),
        ),
    ] {
        assert_eq!(reply(input).await, expected, "{input}");
    }
    let usage = reply("/mcp help").await;
    assert!(
        usage.contains("\n/mcp prompts [服务器]：") && usage.contains("\n/mcp prompt <服务器>")
    );
    for input in [
        "/mcp prompt",
        "/mcp prompt notes",
        "/mcp prompts notes github",
    ] {
        assert_eq!(reply(input).await, usage, "{input}");
    }
    assert_eq!(fake.gets(), [("plain".to_owned(), json!({}))]);
    assert!(model.requests.lock().unwrap().is_empty());
    assert!(store.read("cli").await.unwrap().is_empty());

    // A server that cannot connect explains why it has no such prompt.
    let app = dir.mcp_app(model.clone(), store.clone(), Some(two_mcp_servers(&dir)));
    let missing = app
        .respond("cli", "/mcp prompt github standup", None, None)
        .await
        .unwrap();
    assert!(
        missing.starts_with("github 没有名为 standup 的 prompt。服务器不可用："),
        "{missing}"
    );
    assert!(model.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn mcp_tools_mount_for_the_topic_only_on_servers_that_set_mount() {
    for mount in [false, true] {
        let dir = Temp::new();
        let fake = FakePrompts::start();
        let model = Arc::new(Script {
            tool_calls: vec![
                call(
                    "mcp_call",
                    json!({"name": "notes__lookup", "arguments": {"q": "a"}}),
                ),
                call("notes__lookup", json!({"q": "b"})),
            ],
            ..Default::default()
        });
        let store = Arc::new(InMemoryTapeStore::default());
        let mcp = notes_mcp(&dir, &fake.url, mount);
        dir.install_test_skill().await;
        let app = App::new(
            model.clone(),
            model.clone(),
            store.clone(),
            Memory::open(&dir.0).unwrap(),
            AppSettings {
                file_delivery: Some((
                    Arc::new(Owners::new(None, None)),
                    crate::test_support::local_policy(&dir.0),
                )),
                shell: Some(dir.shell()),
                mcp: Some(mcp),
                ..dir.settings(model.clone())
            },
        )
        .unwrap();
        let tape = "telegram:7";
        let reply = app.respond(tape, "Look it up", None, None).await.unwrap();
        assert_eq!(reply, "Scripted reply");

        let tables = model
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.tools.clone())
            .collect::<Vec<_>>();
        assert_eq!(tables.len(), 3);
        assert!(tables[0].iter().map(|tool| tool.name.as_str()).eq([
            #[cfg(target_os = "macos")]
            "macos_ui",
            "mcp_call",
            "mcp_read",
            "mcp_search",
            "memory",
            "memory_search",
            "reply",
            "shell",
            "subagent",
            "task_cancel",
            "task_create",
            "task_list",
            "transcript_read",
            "transcript_search",
            "send_file",
            "skill",
            "file_read",
            "file_write",
            "file_edit",
        ]));
        let results = store
            .read(tape)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|entry| match entry.kind {
                EntryKind::Message(Message::Tool(result)) => Some(result),
                _ => None,
            })
            .collect::<Vec<_>>();
        let status = app.respond(tape, "/mcp", None, None).await.unwrap();
        if mount {
            let mounted = tables[1].last().unwrap();
            assert_eq!(mounted.name, "notes__lookup");
            assert!(mounted.description.starts_with("Look up a note. "));
            assert!(mounted.description.contains("Approval pending"));
            assert_eq!(tables[1][..tables[0].len()], tables[0][..]);
            assert_eq!(tables[1].len(), tables[0].len() + 1);
            assert_eq!(tables[2], tables[1], "unchanged without a new mount");
            assert_eq!(
                results[0].content,
                "found a\nLoaded for the current context: notes__lookup. From the next step, call it \
                 directly."
            );
            assert_eq!(
                (results[1].content.as_str(), results[1].is_error),
                ("found b", false)
            );
            assert!(status.contains("\n当前已加载：notes__lookup"), "{status}");
        } else {
            assert!(tables.iter().all(|table| *table == tables[0]));
            assert!(tables[0].iter().all(|spec| spec.name != "notes__lookup"));
            assert_eq!(results[0].content, "found a");
            assert_eq!(results[1].content, "unknown tool 'notes__lookup'");
            assert!(!status.contains("当前已加载"), "{status}");
        }
    }
}

#[tokio::test]
async fn cli_topics_route_to_distinct_tapes_with_one_permit() {
    use crate::hub::{Submission, Surface};
    use cortana_topic::RouteHint;

    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let judge = Arc::new(Script {
        reply: Some(Ok("new")),
        ..Default::default()
    });
    let app = Arc::new(dir.app(model.clone(), judge, Arc::new(InMemoryTapeStore::default())));
    app.hub.attach("cli", Surface::Terminal);
    for (id, input) in [("first", "hold"), ("second", "a different subject")] {
        app.hub
            .submit(
                &app,
                "cli",
                Submission::new(id.into(), input.into(), RouteHint::Auto),
            )
            .await
            .unwrap();
        if id == "first" {
            time::timeout(Duration::from_secs(3), model.started.notified())
                .await
                .unwrap();
        }
    }
    assert_eq!(app.hub.activity(&app, "cli")["turns"], json!(["first"]));
    assert_eq!(app.hub.activity(&app, "cli")["queued"], 1);
    assert!(app.agent.tape("cli~t2").entries().await.unwrap().is_empty());
    model.release.notify_one();
    time::timeout(Duration::from_secs(3), app.hub.wait_idle("cli"))
        .await
        .unwrap();
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].messages,
        [Message::User("a different subject".into())]
    );
    let system = &requests[1].system;
    let time = system.find("\n\nCurrent time is ").unwrap();
    let topics = system.find("\n\nOther active topics:").unwrap();
    assert!(time < topics);
}

struct WorkCall {
    request: LlmRequest,
    finish: oneshot::Sender<LlmResponse>,
}

impl WorkCall {
    fn finish(self) {
        self.finish.send(LlmResponse::default()).unwrap();
    }
}

struct WorkModel(mpsc::UnboundedSender<WorkCall>);

#[async_trait]
impl Model for WorkModel {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let (finish, finished) = oneshot::channel();
        self.0.send(WorkCall {
            request: request.clone(),
            finish,
        })?;
        Ok(finished.await?)
    }
}

const WORK_TIMEOUT: Duration = Duration::from_secs(5);

fn work_app(dir: &Temp) -> (Arc<App>, mpsc::UnboundedReceiver<WorkCall>) {
    let (send, requests) = mpsc::unbounded_channel();
    let judge = Arc::new(Script {
        reply: Some(Ok("new")),
        ..Default::default()
    });
    let app = dir.app(
        Arc::new(WorkModel(send)),
        judge,
        Arc::new(InMemoryTapeStore::default()),
    );
    (Arc::new(app), requests)
}

async fn submit_work(app: &Arc<App>, conversation: &str, id: &str, text: &str) {
    app.hub
        .submit(
            app,
            conversation,
            Submission::new(id.into(), text.into(), RouteHint::Auto),
        )
        .await
        .unwrap();
}

async fn next_work_call(requests: &mut mpsc::UnboundedReceiver<WorkCall>) -> WorkCall {
    time::timeout(WORK_TIMEOUT, requests.recv())
        .await
        .unwrap()
        .unwrap()
}

fn active_work_block(request: &LlmRequest) -> &str {
    let (prefix, work) = request.system.split_once(ACTIVE_WORK_HEADER).unwrap();
    assert!(prefix.contains("\n\nCurrent time is "), "{prefix}");
    work
}

#[tokio::test]
async fn conversations_see_active_work_from_other_topics_and_channels() {
    let dir = Temp::new();
    let (app, mut requests) = work_app(&dir);
    for name in ["desktop", "telegram:42", "cli"] {
        app.hub.attach(name, Surface::Terminal);
    }

    submit_work(&app, "desktop", "first", "Check orders").await;
    let first = next_work_call(&mut requests).await;
    assert!(
        !first
            .request
            .system
            .contains("Other active work in this process")
    );

    submit_work(&app, "desktop", "second", "Check cache").await;
    let second = next_work_call(&mut requests).await;
    let (prefix, _) = second
        .request
        .system
        .split_once(ACTIVE_WORK_HEADER)
        .unwrap();
    let clock = prefix.find("\n\nCurrent time is ").unwrap();
    let topics = prefix.find("\n\nOther active topics:").unwrap();
    assert!(clock < topics);
    assert_eq!(
        active_work_block(&second.request),
        "\n- [conversation desktop, tape desktop] (running) Check orders"
    );

    let cli_turn = app.live.turn("cli").await;
    submit_work(&app, "cli", "queued", "Review notes").await;
    submit_work(&app, "telegram:42", "observer", "Any updates?").await;
    let observer = next_work_call(&mut requests).await;
    assert_eq!(
        active_work_block(&observer.request),
        "\n- [conversation cli, tape cli] (queued) Review notes\n\
         - [conversation desktop, tape desktop] (running) Check orders\n\
         - [conversation desktop, tape desktop~t2] (running) Check cache"
    );

    first.finish();
    second.finish();
    observer.finish();
    drop(cli_turn);
    next_work_call(&mut requests).await.finish();
    time::timeout(WORK_TIMEOUT, async {
        for name in ["desktop", "telegram:42", "cli"] {
            app.hub.wait_idle(name).await;
        }
    })
    .await
    .unwrap();
}

struct WorkOutbox;

#[async_trait]
impl cortana_live::Outbox for WorkOutbox {
    fn accepts(&self, origin: &str) -> bool {
        origin == "desktop"
    }

    async fn send(&self, _: &str, _: &str, _: &str) -> Result<(), BoxError> {
        Ok(())
    }
}

async fn schedule_work(app: &App, prompt: &str) {
    let tool = app
        .live
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == "task_create")
        .unwrap();
    let args = json!({"prompt": prompt});
    tool.call(
        &cortana_core::ToolContext {
            run: RunContext {
                run_id: "schedule-work".into(),
                tape: app.agent.tape("desktop"),
                state: Arc::default(),
                step: 1,
            },
            call: call("task_create", args.clone()),
        },
        args,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn conversations_and_tasks_see_other_work_through_task_completion() {
    let dir = Temp::new();
    let (app, mut requests) = work_app(&dir);
    app.hub.attach("desktop", Surface::Terminal);
    schedule_work(&app, "Reconcile invoices").await;
    let (stop, stopping) = oneshot::channel();
    let scheduler = tokio::spawn(app.live.clone().run_until(
        app.agent.clone(),
        Arc::new(WorkOutbox),
        async {
            let _ = stopping.await;
        },
    ));
    let first = next_work_call(&mut requests).await;
    assert!(
        !first
            .request
            .system
            .contains("Other active work in this process")
    );

    submit_work(&app, "desktop", "first", "Check orders").await;
    let desktop = next_work_call(&mut requests).await;
    assert_eq!(
        active_work_block(&desktop.request),
        "\n- [task #1, tape cortana:task:1, origin desktop] (running) Reconcile invoices"
    );

    schedule_work(&app, "Review payments").await;
    let second = next_work_call(&mut requests).await;
    assert_eq!(
        active_work_block(&second.request),
        "\n- [conversation desktop, tape desktop] (running) Check orders\n\
         - [task #1, tape cortana:task:1, origin desktop] (running) Reconcile invoices"
    );

    first.finish();
    second.finish();
    time::timeout(WORK_TIMEOUT, async {
        while !app.live.running_tasks().is_empty() {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    desktop
        .finish
        .send(LlmResponse {
            message: AssistantMessage {
                tool_calls: vec![call("task_list", json!({}))],
                ..Default::default()
            },
            ..Default::default()
        })
        .unwrap();
    let next_step = next_work_call(&mut requests).await;
    assert!(
        !next_step
            .request
            .system
            .contains("Other active work in this process")
    );
    next_step.finish();
    time::timeout(WORK_TIMEOUT, app.hub.wait_idle("desktop"))
        .await
        .unwrap();

    submit_work(&app, "desktop", "later", "Follow up").await;
    let later = next_work_call(&mut requests).await;
    assert!(
        !later
            .request
            .system
            .contains("Other active work in this process")
    );
    later.finish();
    time::timeout(WORK_TIMEOUT, app.hub.wait_idle("desktop"))
        .await
        .unwrap();
    stop.send(()).unwrap();
    time::timeout(WORK_TIMEOUT, scheduler)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn active_work_folds_and_truncates_descriptions() {
    let mut item = ActiveConversationWork {
        conversation: "desktop".into(),
        topic_id: 1,
        tape: "desktop".into(),
        title: String::new(),
        status: "running",
        request: String::new(),
    };
    let row = "\n- [conversation desktop, tape desktop] (running)";
    for (title, request, suffix) in [
        (" \n\t", " \u{3000}", ""),
        ("  Topic\n title  ", " \t", " Topic title"),
        ("", " Check\n\t invoices ", " Check invoices"),
        (
            "Check  invoices",
            " Check\u{3000}invoices ",
            " Check invoices",
        ),
        (
            "  Topic\n title  ",
            "Check\tinvoices",
            " Topic title: Check invoices",
        ),
    ] {
        item.title = title.into();
        item.request = request.into();
        assert_eq!(conversation_work_line(&item), format!("{row}{suffix}"));
    }

    let title = "题".repeat(40);
    let request = "🙂".repeat(120);
    item.title = format!(" {title}字\n");
    item.request = format!("\t{request}\n Next");
    assert_eq!(
        conversation_work_line(&item),
        format!("{row} {title}...: {request}...")
    );
    assert_eq!(work_preview("  ab\n ", 2), "ab");
    assert_eq!(work_preview("ab\n cd", 3), "ab...");

    let mut task = RunningTaskSummary {
        id: 1,
        tape: "cortana:task:1".into(),
        origin: "desktop".into(),
        thread: None,
        prompt: " \n\t".into(),
    };
    let row = "\n- [task #1, tape cortana:task:1, origin desktop] (running)";
    assert_eq!(task_work_line(&task), row);
    task.prompt = format!(" {request}🙂\n");
    assert_eq!(task_work_line(&task), format!("{row} {request}..."));
}

#[test]
fn active_work_caps_each_kind_and_shares_the_byte_budget() {
    let mut conversations: Vec<_> = (1..=10)
        .map(|id| ActiveConversationWork {
            conversation: "desktop".into(),
            topic_id: id,
            tape: format!("desktop~t{id}"),
            title: "Topic".into(),
            status: "queued",
            request: "Check data".into(),
        })
        .collect();
    let mut tasks: Vec<_> = (1..=10)
        .map(|id| RunningTaskSummary {
            id,
            tape: format!("cortana:task:{id}"),
            origin: "desktop".into(),
            thread: None,
            prompt: "Check data".into(),
        })
        .collect();
    let prompt = active_work_prompt(&conversations, &tasks).unwrap();
    assert_eq!(prompt.matches("\n- [conversation ").count(), 8);
    assert_eq!(prompt.matches("\n- [task #").count(), 8);
    assert!(prompt.ends_with("\n- ... (4 more)"));

    for item in &mut conversations {
        item.title = "🙂".repeat(80);
        item.request = "🧾".repeat(160);
    }
    conversations[7].title = "short".into();
    conversations[7].request = "short".into();
    for task in &mut tasks {
        task.prompt = "🔎".repeat(160);
    }
    let prompt = active_work_prompt(&conversations, &tasks).unwrap();
    let conversations_shown = prompt.matches("\n- [conversation ").count();
    let tasks_shown = prompt.matches("\n- [task #").count();
    assert!(prompt.len() <= 2400);
    assert!((1..8).contains(&conversations_shown));
    assert!((1..8).contains(&tasks_shown));
    assert!(!prompt.contains("desktop~t8"));
    let omitted = 20 - conversations_shown - tasks_shown;
    assert!(prompt.ends_with(&format!("\n- ... ({omitted} more)")));
}

#[cfg(unix)]
#[tokio::test]
async fn configured_shell_model_fast_screen_escalates_to_the_main_reviewer() {
    use cortana_core::{ToolCall, ToolContext};
    use cortana_provider_openai::OpenAiConfig;
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let fast_request = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut input = BufReader::new(stream);
        let mut line = String::new();
        input.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("POST /v1/chat/completions "));
        let mut length = None;
        loop {
            line.clear();
            input.read_line(&mut line).await.unwrap();
            if line.trim().is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':')
                && key.eq_ignore_ascii_case("content-length")
            {
                length = Some(value.trim().parse().unwrap());
            }
        }
        let mut data = vec![0; length.unwrap()];
        input.read_exact(&mut data).await.unwrap();
        let body: Value = serde_json::from_slice(&data).unwrap();
        let sse = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ask\"}}]}\n\ndata: [DONE]\n\n";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
            sse.len()
        );
        input
            .into_inner()
            .write_all(response.as_bytes())
            .await
            .unwrap();
        body
    });

    let main = Arc::new(Script {
        reply: Some(Ok(r#"{"decision":"allow","reason":"Local fixture"}"#)),
        ..Default::default()
    });
    let main_model: Arc<dyn Model> = main.clone();
    let main_config = OpenAiConfig {
        model: "main".into(),
        base_url: "http://127.0.0.1:9/v1".into(),
        ..Default::default()
    };
    let config = crate::build_shell_config(
        crate::config::ShellSetup {
            powershell: Default::default(),
            env: Default::default(),
            home: "/tmp".into(),
            rules: Default::default(),
            approval: crate::config::ShellApproval::Auto(Some(crate::config::JudgeConfig::OpenAi(
                OpenAiConfig {
                    model: "shell-fast".into(),
                    base_url: endpoint,
                    read_timeout: Duration::from_secs(3),
                    extra: serde_json::Map::from_iter([("reasoning_effort".into(), json!("high"))]),
                    ..Default::default()
                },
            ))),
        },
        crate::test_support::local_policy(std::path::Path::new("/tmp")),
        &main_config,
        &main_model,
    )
    .unwrap();
    let tool = cortana_shell::Shell::new(
        config.0,
        Arc::new(crate::shell_prompts::ShellAuthorizer {
            owners: Arc::new(Owners::default()),
            policy: config.1,
        }),
    )
    .tool();
    let args = json!({"command":"printf checked; :"});
    let ctx = ToolContext {
        run: RunContext {
            run_id: "offline".into(),
            tape: cortana_core::Tape::new("fixture", Arc::new(InMemoryTapeStore::default())),
            state: Arc::default(),
            step: 1,
        },
        call: ToolCall {
            id: "command".into(),
            name: "shell".into(),
            arguments: args.clone(),
        },
    };
    let output = tool.call(&ctx, args).await.unwrap();
    assert!(output.ends_with("checked"));
    let body = fast_request.await.unwrap();
    assert_eq!(body["model"], "shell-fast");
    assert!(body.get("reasoning_effort").is_none());
    let review = main.requests.lock().unwrap();
    assert_eq!(review.len(), 1);
    let [
        Message::User(payload),
        Message::Assistant(fast),
        Message::User(_),
    ] = review[0].messages.as_slice()
    else {
        panic!("expected review to extend the fast-screen prefix")
    };
    assert_eq!(payload, body["messages"][1]["content"].as_str().unwrap());
    assert_eq!(fast.content, "ask");
}

#[tokio::test]
async fn browser_guidance_requires_a_site_enabled_server() {
    for (names, enabled) in [
        (&["edge"][..], true),
        (&["github"][..], false),
        (&[][..], false),
    ] {
        let dir = Temp::new();
        let model = Arc::new(Script::default());
        let mcp = local_mcp(&dir, names, json!({"version": 1, "tools": {}}));
        assert_eq!(mcp.has_site_servers(), enabled);
        let app = dir.mcp_app(
            model.clone(),
            Arc::new(InMemoryTapeStore::default()),
            Some(mcp),
        );
        app.respond("cli", "Check browsing tools", None, None)
            .await
            .unwrap();
        let requests = model.requests.lock().unwrap();
        let system = &requests[0].system;
        assert_eq!(system.contains("\n\n## Tools\n"), enabled);
        for clause in [
            "including filling and submitting the required fields",
            "Verify the account, destination and scope before acting",
            "CLI tools, APIs, local files, or scripts",
            "interactive UI, client-side rendering",
            "use UI tools such as `browser_snapshot`, `browser_click`, and `browser_type`",
            "Do not use `browser_evaluate` or other scripts for any step the UI can handle",
            "Check open tabs with `browser_tabs` (action `list`)",
            "reuse a tab already open at the same URL",
            "pass it on every page tool to work on separate tabs in parallel without switching focus",
            "Avoid `browser_tabs` (action `focus`) unless the owner or page strictly requires the foreground",
            "On legacy servers without `tabId`, use `browser_tabs` (action `select`) by index",
            "`Chrome may have detached the debugger`, `Current tab was closed`, or `Tab ... was closed`",
            "Never loop on `browser_tabs` (action `new`)",
            "passing `tabId` when supported",
            "navigate your existing tab with `browser_navigate`",
            "Use `browser_tabs` (action `new`) only when you need a separate tab",
            "Close the tabs you opened with `browser_tabs` (action `close`)",
            "Never close tabs you did not open",
            "never call `browser_close`",
        ] {
            assert_eq!(system.contains(clause), enabled, "{system}");
        }
        assert!(!system.contains("`shell`"));
    }
}

#[tokio::test]
async fn coding_agents_appear_together_before_fallback_files() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let owner = Arc::new(Owners::default());
    let mut settings = dir.settings(model.clone());
    settings.claude_code = Some(
        ClaudeCode::open(
            cortana_claude_code::ClaudeCodeConfig {
                sessions_path: dir.0.join("claude-code-sessions.json"),
                ..Default::default()
            },
            owner.clone(),
        )
        .unwrap(),
    );
    settings.codex = Some(
        Codex::new(
            cortana_codex::CodexConfig {
                sessions_path: dir.0.join("codex-sessions.json"),
                ..Default::default()
            },
            owner,
        )
        .unwrap(),
    );
    let app = App::new(
        model.clone(),
        model.clone(),
        Arc::new(InMemoryTapeStore::default()),
        Memory::open(&dir.0).unwrap(),
        settings,
    )
    .unwrap();
    app.respond("cli", "Check tools", None, None).await.unwrap();
    let requests = model.requests.lock().unwrap();
    let names = requests[0]
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert!(names.windows(4).any(|group| group
        == [
            "claude_code",
            "claude_code_sessions",
            "codex",
            "codex_sessions"
        ]));
    assert!(names.ends_with(&["file_read", "file_write", "file_edit"]));
}

#[cfg(unix)]
#[path = "code_agent_tests.rs"]
mod code_agent;
#[path = "subagent_tests.rs"]
mod subagent_tests;
#[cfg(target_os = "macos")]
#[path = "verify_subagent_real.rs"]
mod verify_subagent_real;
