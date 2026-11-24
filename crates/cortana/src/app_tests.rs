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
use tokio::sync::Notify;

use super::*;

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
        }
    }

    fn app(&self, model: Arc<dyn Model>, judge: Arc<dyn Model>, store: Arc<dyn TapeStore>) -> App {
        App::new(
            model,
            judge,
            store,
            Memory::open(&self.0).unwrap(),
            AppSettings {
                context_tokens: 64_000,
                persona: "Persona".into(),
                live: self.live_config(),
                claude_code: None,
            },
        )
        .unwrap()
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

#[async_trait]
impl Conversation for TestConversation {
    fn next_if(&self, accept: &dyn Fn(&str) -> bool) -> Option<String> {
        let mut queue = self.queued.lock().unwrap();
        if accept(queue.front()?) {
            queue.pop_front()
        } else {
            None
        }
    }

    async fn send(&self, text: &str) -> Result<(), BoxError> {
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
async fn telegram_treats_new_as_text_and_supports_manual_dreaming() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let judge = Arc::new(Script {
        reply: Some(Ok("continue")),
        ..Default::default()
    });
    let store = Arc::new(InMemoryTapeStore::default());
    let app = dir.app(model.clone(), judge.clone(), store.clone());
    let conversation = Arc::new(TestConversation::default());
    let reply = |text| app.telegram_reply(123, text, conversation.clone());
    assert!(reply("/start payload").await.contains("I'm Cortana"));
    assert!(model.requests.lock().unwrap().is_empty());
    assert_eq!(reply("remember my words").await, "Scripted reply");
    assert_eq!(reply("/new").await, "Scripted reply");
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
                "memory",
                "memory_search",
                "reply",
                "task_cancel",
                "task_create",
                "task_list",
                "transcript_read",
                "transcript_search"
            ]
        );
        assert!(matches!(&calls[1].messages[..],
            [Message::User(old), Message::Assistant(_), Message::User(input)]
            if old == "remember my words" && input == "/new"));
    }
    let entries = store.read("telegram:123").await.unwrap();
    assert_eq!(entries.len(), 6);
    assert_eq!(
        entries[3].kind,
        EntryKind::Message(Message::User("/new".into()))
    );
    assert_eq!(judge.requests.lock().unwrap().len(), 1);
    let report = reply("/dream").await;
    assert!(
        report.contains("Consolidated 6 entries across 1 conversation")
            && report.contains("Dreamed")
    );
    assert_eq!(
        reply("/dream").await,
        "No new conversations to consolidate."
    );
    assert_eq!(judge.requests.lock().unwrap().len(), 1);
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
    for (tape, command) in [("cli", "/dream"), ("telegram:1", " /start payload")] {
        let conversation = Arc::new(TestConversation::default());
        conversation.enqueue(&[command, "hi"]);
        app.respond(tape, "Check commands", Some(conversation.clone()), None)
            .await
            .unwrap();
        let queued = conversation.queued.lock().unwrap();
        assert!(queued.iter().map(String::as_str).eq([command, "hi"]));
    }
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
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
    assert_eq!(
        app.respond("cli", "The first topic", None, None)
            .await
            .unwrap(),
        "Scripted reply"
    );
    assert!(judge.requests.lock().unwrap().is_empty());
    assert_eq!(
        app.respond("cli", "A separate question", None, None)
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
        matches!(&calls[1].messages[..], [Message::User(note), Message::User(input)]
        if note.contains("short-term memory") && input == "A separate question")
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
        Arc::new(crate::OwnerPrompts::Terminal(crate::Terminal::default())),
    )
    .unwrap();
    let app = App::new(
        model.clone(),
        model.clone(),
        store.clone(),
        Memory::open(&dir.0).unwrap(),
        AppSettings {
            context_tokens: 64_000,
            persona: "Persona".into(),
            live: dir.live_config(),
            claude_code: Some(claude_code),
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
    assert_eq!(results[0].content, FOREGROUND_CLAUDE_CODE);
}

#[tokio::test]
async fn task_runs_may_call_claude_code() {
    let run = |origin: Option<&str>| RunContext {
        run_id: "test".into(),
        tape: cortana_core::Tape::new(
            if origin.is_some() {
                "cortana:task:1"
            } else {
                "telegram:1"
            },
            Arc::new(InMemoryTapeStore::default()),
        ),
        state: Arc::new(origin.map_or_else(serde_json::Map::new, |origin| {
            serde_json::Map::from_iter([("cortana.live.origin".into(), origin.into())])
        })),
        step: 1,
    };
    let decide = async |run: &RunContext, name: &str| {
        let mut call = ToolCall {
            id: "call".into(),
            name: name.into(),
            arguments: serde_json::json!({}),
        };
        BackgroundClaudeCode
            .before_tool_call(run, &mut call)
            .await
            .unwrap()
    };
    assert_eq!(
        decide(&run(None), "claude_code").await,
        ToolDecision::Deny(FOREGROUND_CLAUDE_CODE.into())
    );
    assert_eq!(
        decide(&run(None), "claude_code_sessions").await,
        ToolDecision::Proceed
    );
    assert_eq!(
        decide(&run(Some("telegram:1")), "claude_code").await,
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
        Arc::new(crate::OwnerPrompts::Terminal(crate::Terminal::default())),
    )
    .unwrap();
    let app = App::new(
        model.clone(),
        model.clone(),
        Arc::new(InMemoryTapeStore::default()),
        Memory::open(&dir.0).unwrap(),
        AppSettings {
            context_tokens: 64_000,
            persona: "Persona".into(),
            live: dir.live_config(),
            claude_code: Some(claude_code),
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
