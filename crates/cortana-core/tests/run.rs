use std::{
    collections::VecDeque,
    error::Error as _,
    future::{Future, pending, poll_fn},
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::Poll,
};

use async_trait::async_trait;
use cortana_core::{
    Agent, AssistantMessage, BoxError, Delta, EntryKind, Error, Hook, InMemoryTapeStore,
    LlmRequest, LlmResponse, Message, Model, ModelError, RunContext, RunEvent, RunOptions,
    RunOutput, TapeEntry, TapeStore, Tool, ToolCall, ToolDecision, ToolError, ToolResult,
    ToolSource, Usage, tool,
};
use futures::{
    channel::oneshot,
    future::{AbortHandle, Abortable},
};
use serde_json::{Map, Value, json};

struct Reply {
    outcome: Result<LlmResponse, BoxError>,
    deltas: Vec<Delta>,
}

fn reply(content: &str, calls: Vec<ToolCall>) -> Reply {
    Reply {
        outcome: Ok(LlmResponse {
            message: AssistantMessage {
                content: content.into(),
                tool_calls: calls,
                provider_data: None,
            },
            usage: Usage {
                input_tokens: 3,
                output_tokens: 2,
            },
        }),
        deltas: Vec::new(),
    }
}

struct ScriptedModel {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<LlmRequest>>,
}

impl ScriptedModel {
    fn new(replies: impl IntoIterator<Item = Reply>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into_iter().collect()),
            requests: Mutex::default(),
        })
    }
}

#[async_trait]
impl Model for ScriptedModel {
    async fn complete(
        &self,
        request: &LlmRequest,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        self.requests.lock().unwrap().push(request.clone());
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected model call");
        for delta in reply.deltas {
            on_delta(delta);
        }
        reply.outcome
    }
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

#[tokio::test]
async fn run_with_meta_records_caller_metadata_only_on_the_initial_message() {
    let agent = Agent::builder(ScriptedModel::new([reply("Done", Vec::new())])).build();
    let tape = agent.tape("chat");
    let input_meta = Map::from_iter([
        ("source".into(), json!("approval")),
        ("owner_note".into(), json!("Inspect first")),
        ("run_id".into(), json!("caller id")),
    ]);
    let output = agent
        .run_with_meta(&tape, "Internal update", input_meta, RunOptions::default())
        .await
        .unwrap();
    let entries = tape.entries().await.unwrap();
    assert_eq!(
        entries[0].kind,
        EntryKind::Message(Message::User("Internal update".into()))
    );
    assert_eq!(
        entries[0].meta,
        json!({"source":"approval", "owner_note":"Inspect first", "run_id": output.run_id})
    );
    assert!(
        entries[1..]
            .iter()
            .all(|entry| entry.meta == json!({"run_id": output.run_id}))
    );
}

fn result(call: &ToolCall, content: &str, is_error: bool) -> ToolResult {
    ToolResult {
        call_id: call.id.clone(),
        name: call.name.clone(),
        content: content.into(),
        is_error,
        images: Vec::new(),
    }
}

fn audit_data(entries: &[TapeEntry]) -> &Value {
    let EntryKind::Event { name, data } = &entries.last().unwrap().kind else {
        panic!("final entry is not a run event");
    };
    assert_eq!(name, "run");
    data
}

#[test]
fn model_error_preserves_classification_and_source() {
    let error = ModelError::http(503, "temporarily unavailable", true)
        .with_source(Box::new(io::Error::from(io::ErrorKind::TimedOut)));
    assert_eq!(error.to_string(), "temporarily unavailable");
    assert_eq!(error.status(), Some(503));
    assert!(error.is_retryable());
    assert_eq!(
        error
            .source()
            .unwrap()
            .downcast_ref::<io::Error>()
            .unwrap()
            .kind(),
        io::ErrorKind::TimedOut
    );
    let error = Error::Model(error.into());
    assert_eq!(error.model_error().unwrap().status(), Some(503));
    assert!(error.is_retryable_model_error());
    assert!(!Error::Model("legacy error".into()).is_retryable_model_error());
    assert!(
        Error::Store(ModelError::new("store error", true).into())
            .model_error()
            .is_none()
    );

    let error = ModelError::new("invalid response", false);
    assert_eq!(error.status(), None);
    assert!(!error.is_retryable());
    assert!(error.source().is_none());
}

#[tokio::test]
async fn continue_run_uses_the_saved_prompt_and_tool_result_after_a_model_failure() {
    #[derive(Default)]
    struct Starts(Mutex<Vec<String>>);

    #[async_trait]
    impl Hook for Starts {
        async fn on_run_start(&self, _: &RunContext, input: &str) -> Result<(), BoxError> {
            self.0.lock().unwrap().push(input.to_owned());
            Ok(())
        }
    }

    let call = call("saved", "lookup", json!({}));
    let model = ScriptedModel::new([
        reply("", vec![call.clone()]),
        Reply {
            outcome: Err(ModelError::http(529, "overloaded", true).into()),
            deltas: vec![],
        },
        reply("Recovered", vec![]),
    ]);
    let starts = Arc::new(Starts::default());
    let agent = Agent::builder(model.clone())
        .tool(tool("lookup", "Look up a value", json!({}), |_, _| async {
            Ok("saved value".into())
        }))
        .hook(starts.clone())
        .build();
    let tape = agent.tape("retry");
    let error = agent
        .run(&tape, "Check the value", RunOptions::default())
        .await
        .unwrap_err();
    assert!(error.is_retryable_model_error());
    let entries = tape.entries().await.unwrap();
    let failure = audit_data(&entries);
    assert_eq!(failure["status"], "error");
    assert_eq!(failure["error"], "model call failed (overloaded)");
    assert_eq!(failure["steps"], 2);
    assert_eq!(failure["retryable"], true);
    assert_eq!(failure["status_code"], 529);
    assert_eq!(failure["last_input_tokens"], 3);
    assert_eq!(failure["usage"]["output_tokens"], 2);

    let output = agent
        .continue_run(&tape, RunOptions::default())
        .await
        .unwrap();
    assert_eq!(output.text, "Recovered");
    assert_ne!(failure["run_id"], output.run_id);
    assert_eq!(*starts.0.lock().unwrap(), ["Check the value", ""]);
    {
        let requests = model.requests.lock().unwrap();
        assert_eq!(requests[1].messages, requests[2].messages);
        assert_eq!(
            requests[2].messages.last(),
            Some(&Message::Tool(result(&call, "saved value", false)))
        );
    }
    let entries = tape.entries().await.unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::Message(Message::User(_))))
            .count(),
        1
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::Message(Message::Tool(_))))
            .count(),
        1
    );
}

#[tokio::test]
async fn run_event_records_retryability_when_the_model_classifies_the_error() {
    let model = ScriptedModel::new([
        Reply {
            outcome: Err(ModelError::new("invalid response", false).into()),
            deltas: vec![],
        },
        Reply {
            outcome: Err("legacy model error".into()),
            deltas: vec![],
        },
    ]);
    let agent = Agent::builder(model).build();
    let tape = agent.tape("error metadata");
    for retryable in [Some(false), None] {
        assert!(
            !agent
                .run(&tape, "Try", RunOptions::default())
                .await
                .unwrap_err()
                .is_retryable_model_error()
        );
        let entries = tape.entries().await.unwrap();
        let failure = audit_data(&entries);
        assert_eq!(failure["retryable"].as_bool(), retryable);
        assert!(failure.get("status_code").is_none());
    }
}

#[tokio::test]
async fn single_step_answers_with_the_supplied_system_prompt() {
    let model = ScriptedModel::new([reply("Hello", vec![])]);
    let agent = Agent::builder(model.clone())
        .system_prompt("Be concise")
        .build();
    let tape = agent.tape("hello");
    let output = agent
        .run(&tape, "Greet me", RunOptions::default())
        .await
        .unwrap();

    assert_eq!(output.text, "Hello");
    assert_eq!(output.steps, 1);
    assert_eq!(
        output.usage,
        Usage {
            input_tokens: 3,
            output_tokens: 2
        }
    );
    assert_eq!(
        *model.requests.lock().unwrap(),
        [LlmRequest {
            system: "Be concise".into(),
            messages: vec![Message::User("Greet me".into())],
            user_images: Default::default(),
            tools: vec![],
            disable_tool_calls: false,
        }]
    );
    let entries = tape.entries().await.unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(audit_data(&entries)["status"], "ok");
    assert!(agent.tape("other").entries().await.unwrap().is_empty());
}

#[tokio::test]
async fn tool_loop_records_exact_history_and_streams_events_in_order() {
    let echo_call = call("echo-1", "echo", json!({"text": "hello"}));
    let mut first = reply("Checking", vec![echo_call.clone()]);
    let response = first.outcome.as_mut().unwrap();
    response.message.provider_data = Some(json!({"signature": ["opaque", 5]}));
    let first_message = response.message.clone();
    first.deltas = vec![
        Delta::Reasoning("Need a tool".into()),
        Delta::Text("Checking".into()),
    ];
    let mut last = reply("It said hello", vec![]);
    let response = last.outcome.as_mut().unwrap();
    response.usage = Usage {
        input_tokens: 7,
        output_tokens: 1,
    };
    let last_message = response.message.clone();
    last.deltas = vec![Delta::Text("It said hello".into())];
    let model = ScriptedModel::new([first, last]);
    let agent = Agent::builder(model.clone())
        .tool(tool("echo", "Old", json!({}), |_, _| async {
            panic!("old tool executed")
        }))
        .tool(tool(
            "echo",
            "Echo text",
            json!({"type": "object"}),
            |ctx, args| async move {
                assert_eq!(ctx.run.tape.name(), "exact");
                assert_eq!(ctx.run.step, 1);
                assert_eq!(ctx.call.arguments, args);
                Ok(args["text"].as_str().unwrap().to_owned())
            },
        ))
        .build();
    let tape = agent.tape("exact");
    let mut events = Vec::new();
    let output = agent
        .run(
            &tape,
            "Use echo",
            RunOptions {
                on_event: Some(&mut |event| events.push(event)),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(output.text, "It said hello");
    assert_eq!(output.steps, 2);
    assert_eq!(
        output.usage,
        Usage {
            input_tokens: 10,
            output_tokens: 3
        }
    );
    let tool_result = result(&echo_call, "hello", false);
    assert_eq!(
        events,
        [
            RunEvent::Reasoning("Need a tool".into()),
            RunEvent::Text("Checking".into()),
            RunEvent::ToolStart(echo_call),
            RunEvent::ToolEnd(tool_result.clone()),
            RunEvent::Text("It said hello".into()),
        ]
    );

    let expected = [
        EntryKind::Message(Message::User("Use echo".into())),
        EntryKind::Message(Message::Assistant(first_message.clone())),
        EntryKind::Message(Message::Tool(tool_result.clone())),
        EntryKind::Message(Message::Assistant(last_message)),
        EntryKind::Event {
            name: "run".into(),
            data: json!({
                "run_id": output.run_id, "status": "ok", "steps": 2,
                "usage": {"input_tokens": 10, "output_tokens": 3}, "last_input_tokens": 7
            }),
        },
    ];
    let entries = tape.entries().await.unwrap();
    assert_eq!(entries.len(), expected.len());
    for (index, (entry, kind)) in entries.iter().zip(expected).enumerate() {
        assert_eq!(entry.id, index as u64 + 1);
        assert!(entry.at > 0);
        assert_eq!(entry.kind, kind);
        assert_eq!(entry.meta, json!({"run_id": output.run_id}));
    }

    let requests = model.requests.lock().unwrap();
    assert_eq!(requests[0].tools.len(), 1);
    assert_eq!(requests[0].tools[0].description, "Echo text");
    assert_eq!(
        requests[1].messages,
        [
            Message::User("Use echo".into()),
            Message::Assistant(first_message),
            Message::Tool(tool_result),
        ]
    );
}

#[tokio::test]
async fn forwards_stream_reset_and_records_only_the_final_completion() {
    let mut recovered = reply("Recovered reply", vec![]);
    let assistant = &mut recovered.outcome.as_mut().unwrap().message;
    assistant.provider_data = Some(json!({"reasoning_content":"Recovered reasoning"}));
    let assistant = assistant.clone();
    recovered.deltas = vec![
        Delta::Reasoning("Partial reasoning".into()),
        Delta::Text("Partial reply".into()),
        Delta::Reset,
        Delta::Reasoning("Recovered reasoning".into()),
        Delta::Text("Recovered reply".into()),
    ];
    let agent = Agent::builder(ScriptedModel::new([recovered])).build();
    let tape = agent.tape("retry");
    let mut events = Vec::new();
    let output = agent
        .run(
            &tape,
            "Start",
            RunOptions {
                on_event: Some(&mut |event| events.push(event)),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(output.text, "Recovered reply");
    assert_eq!(output.steps, 1);
    assert_eq!(
        events,
        [
            RunEvent::Reasoning("Partial reasoning".into()),
            RunEvent::Text("Partial reply".into()),
            RunEvent::Reset,
            RunEvent::Reasoning("Recovered reasoning".into()),
            RunEvent::Text("Recovered reply".into()),
        ]
    );
    let entries = tape.entries().await.unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(
        entries[0].kind,
        EntryKind::Message(Message::User("Start".into()))
    );
    assert_eq!(
        entries[1].kind,
        EntryKind::Message(Message::Assistant(assistant))
    );
    assert!(matches!(&entries[2].kind, EntryKind::Event { name, .. } if name == "run"));
}

#[tokio::test]
async fn run_event_omits_last_input_tokens_when_the_final_step_has_no_usage() {
    let mut middle = reply("Still working", vec![call("2", "work", json!({}))]);
    middle.outcome.as_mut().unwrap().usage.input_tokens = 12;
    let mut last = reply("Done", vec![]);
    last.outcome.as_mut().unwrap().usage = Usage::default();
    let model = ScriptedModel::new([
        reply("Start", vec![call("1", "work", json!({}))]),
        middle,
        last,
    ]);
    let agent = Agent::builder(model)
        .tool(tool("work", "Work", json!({}), |_, _| async {
            Ok("ok".into())
        }))
        .build();
    let tape = agent.tape("last-usage");
    agent
        .run(&tape, "Work", RunOptions::default())
        .await
        .unwrap();

    let entries = tape.entries().await.unwrap();
    let data = audit_data(&entries);
    assert_eq!(data["usage"]["input_tokens"], 15);
    assert!(data.get("last_input_tokens").is_none());
}

#[tokio::test]
async fn unknown_failed_and_malformed_calls_return_error_results() {
    let unknown = call("1", "unknown", json!({}));
    let invalid = call("2", "parse", json!({"number": "not a number"}));
    let malformed = call("3", "parse", json!("{broken JSON"));
    let model = ScriptedModel::new([
        reply(
            "",
            vec![unknown.clone(), invalid.clone(), malformed.clone()],
        ),
        reply("Handled the failures", vec![]),
    ]);
    let invocations = Arc::new(AtomicUsize::new(0));
    let parse = {
        let invocations = invocations.clone();
        tool("parse", "Parse an integer", json!({}), move |_, args| {
            invocations.fetch_add(1, Ordering::Relaxed);
            async move {
                let number = args["number"].as_str().unwrap().parse::<u64>()?;
                Ok(number.to_string())
            }
        })
    };
    let agent = Agent::builder(model.clone()).tool(parse).build();
    let output = agent
        .run(&agent.tape("errors"), "Try tools", RunOptions::default())
        .await
        .unwrap();
    assert_eq!(output.text, "Handled the failures");
    assert_eq!(output.steps, 2);
    assert_eq!(invocations.load(Ordering::Relaxed), 1);
    let requests = model.requests.lock().unwrap();
    assert_eq!(
        requests[1].messages[2..],
        [
            Message::Tool(result(&unknown, "unknown tool 'unknown'", true)),
            Message::Tool(result(&invalid, "invalid digit found in string", true)),
            Message::Tool(result(
                &malformed,
                "tool arguments are not valid JSON",
                true
            )),
        ]
    );
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Edit,
    Decide,
    Observe,
}

struct ToolHook {
    phase: Phase,
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Hook for ToolHook {
    async fn before_tool_call(
        &self,
        run: &RunContext,
        call: &mut ToolCall,
    ) -> Result<ToolDecision, BoxError> {
        self.log
            .lock()
            .unwrap()
            .push(format!("{:?} before {}", self.phase, call.id));
        match (self.phase, call.id.as_str()) {
            (Phase::Edit, "allow") => {
                call.arguments = json!({"value": run.state["value"]});
                call.id = "attempted change".into();
                call.name = "attempted change".into();
            }
            (Phase::Decide, "deny") => return Ok(ToolDecision::Deny("denied".into())),
            (Phase::Decide, "replace") => return Ok(ToolDecision::Replace("cached".into())),
            (Phase::Observe, "allow") => assert_eq!(call.arguments, json!({"value": "from state"})),
            _ => {}
        }
        Ok(ToolDecision::Proceed)
    }

    async fn after_tool_call(
        &self,
        run: &RunContext,
        call: &ToolCall,
        result: &ToolResult,
    ) -> Result<(), BoxError> {
        let entries = run.tape.entries().await?;
        assert_eq!(
            entries.last().unwrap().kind,
            EntryKind::Message(Message::Tool(result.clone()))
        );
        self.log
            .lock()
            .unwrap()
            .push(format!("{:?} after {}", self.phase, call.id));
        Ok(())
    }
}

#[tokio::test]
async fn tool_hooks_edit_args_and_the_first_decision_wins() {
    let allow = call("allow", "echo", json!("malformed"));
    let deny = call("deny", "echo", json!({}));
    let replace = call("replace", "echo", json!({}));
    let model = ScriptedModel::new([
        reply("", vec![allow.clone(), deny.clone(), replace.clone()]),
        reply("Done", vec![]),
    ]);
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut builder = Agent::builder(model.clone()).tool(tool(
        "echo",
        "Echo",
        json!({}),
        |ctx, args| async move {
            assert_eq!(ctx.call.id, "allow");
            assert_eq!(ctx.run.state["value"], "from state");
            Ok(args["value"].as_str().unwrap().into())
        },
    ));
    for phase in [Phase::Edit, Phase::Decide, Phase::Observe] {
        builder = builder.hook(Arc::new(ToolHook {
            phase,
            log: log.clone(),
        }));
    }
    let agent = builder.build();
    let state = Arc::new(Map::from_iter([("value".into(), json!("from state"))]));
    agent
        .run(
            &agent.tape("policy"),
            "Call echo",
            RunOptions {
                state,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(
        *log.lock().unwrap(),
        [
            "Edit before allow",
            "Decide before allow",
            "Observe before allow",
            "Edit before deny",
            "Decide before deny",
            "Edit before replace",
            "Decide before replace",
            "Edit after allow",
            "Decide after allow",
            "Observe after allow",
            "Edit after deny",
            "Decide after deny",
            "Observe after deny",
            "Edit after replace",
            "Decide after replace",
            "Observe after replace",
        ]
    );
    let requests = model.requests.lock().unwrap();
    assert_eq!(
        requests[1].messages[2..],
        [
            Message::Tool(result(&allow, "from state", false)),
            Message::Tool(result(&deny, "denied", true)),
            Message::Tool(result(&replace, "cached", false)),
        ]
    );
}

struct ModelHook {
    index: u8,
    log: Arc<Mutex<Vec<(&'static str, u8)>>>,
}

#[async_trait]
impl Hook for ModelHook {
    async fn before_llm_call(
        &self,
        _run: &RunContext,
        request: &mut LlmRequest,
    ) -> Result<Option<String>, BoxError> {
        self.log.lock().unwrap().push(("before", self.index));
        match self.index {
            1 => {
                request.system.push_str(" with edit");
                Ok(None)
            }
            2 => {
                assert_eq!(request.system, "System with edit");
                Ok(Some("Short-circuited".into()))
            }
            _ => panic!("before hook ran after a decision"),
        }
    }

    async fn after_llm_call(
        &self,
        _run: &RunContext,
        request: &LlmRequest,
        response: &LlmResponse,
    ) -> Result<(), BoxError> {
        self.log.lock().unwrap().push(("after", self.index));
        assert_eq!(request.system, "System with edit");
        assert_eq!(response.message.content, "Short-circuited");
        assert!(response.message.tool_calls.is_empty());
        assert_eq!(response.usage, Usage::default());
        Ok(())
    }
}

#[tokio::test]
async fn a_model_hook_can_finish_the_call_without_contacting_the_model() {
    let model = ScriptedModel::new([]);
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut builder = Agent::builder(model.clone()).system_prompt("System");
    for index in 1..=3 {
        builder = builder.hook(Arc::new(ModelHook {
            index,
            log: log.clone(),
        }));
    }
    let agent = builder.build();
    let tape = agent.tape("short");
    let mut events = Vec::new();
    let output = agent
        .run(
            &tape,
            "Prompt",
            RunOptions {
                on_event: Some(&mut |event| events.push(event)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(output.text, "Short-circuited");
    assert_eq!(output.steps, 1);
    assert_eq!(output.usage, Usage::default());
    assert_eq!(events, [RunEvent::Text("Short-circuited".into())]);
    assert!(model.requests.lock().unwrap().is_empty());
    assert_eq!(
        *log.lock().unwrap(),
        [
            ("before", 1),
            ("before", 2),
            ("after", 1),
            ("after", 2),
            ("after", 3)
        ]
    );
    assert!(matches!(&tape.entries().await.unwrap()[1].kind,
        EntryKind::Message(Message::Assistant(message)) if message.content == "Short-circuited"));
}

struct ObserveRunCancel<F>(F);

impl<F: Fn(&RunContext) + Send + Sync> Hook for ObserveRunCancel<F> {
    fn on_run_cancel(&self, run: &RunContext) {
        (self.0)(run);
    }
}

#[derive(Default)]
struct FailStart {
    cancelled: AtomicBool,
}

#[async_trait]
impl Hook for FailStart {
    async fn on_run_start(&self, run: &RunContext, prompt: &str) -> Result<(), BoxError> {
        assert_eq!(run.step, 0);
        assert_eq!(prompt, "Block me");
        Err("start blocked".into())
    }

    async fn on_run_end(
        &self,
        _run: &RunContext,
        _outcome: Result<&RunOutput, &Error>,
    ) -> Result<(), BoxError> {
        panic!("run end called after failed start");
    }

    fn on_run_cancel(&self, _: &RunContext) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn a_start_hook_failure_cancels_started_hooks_and_leaves_the_tape_empty() {
    let steps = Arc::new(Mutex::new(Vec::new()));
    let earlier = {
        let steps = steps.clone();
        ObserveRunCancel(move |run: &RunContext| steps.lock().unwrap().push(run.step))
    };
    let failing = Arc::new(FailStart::default());
    let agent = Agent::builder(ScriptedModel::new([]))
        .hook(Arc::new(earlier))
        .hook(failing.clone())
        .build();
    let tape = agent.tape("blocked");
    let error = agent
        .run(&tape, "Block me", RunOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        Error::Hook {
            stage: "on_run_start",
            ..
        }
    ));
    assert!(tape.entries().await.unwrap().is_empty());
    assert_eq!(*steps.lock().unwrap(), [0]);
    assert!(!failing.cancelled.load(Ordering::Relaxed));
}

#[tokio::test]
async fn a_failed_prompt_append_stops_before_finalization() {
    struct EndCheck(AtomicBool);

    #[async_trait]
    impl Hook for EndCheck {
        async fn on_run_end(
            &self,
            _run: &RunContext,
            _outcome: Result<&RunOutput, &Error>,
        ) -> Result<(), BoxError> {
            panic!("run end called before the prompt was recorded");
        }

        fn on_run_cancel(&self, _: &RunContext) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    let hook = Arc::new(EndCheck(AtomicBool::new(false)));
    let agent = Agent::builder(ScriptedModel::new([]))
        .hook(hook.clone())
        .build();
    let error = agent
        .run(&agent.tape(""), "Prompt", RunOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Store(_)));
    assert_eq!(error.source().unwrap().to_string(), "empty tape name");
    assert!(hook.0.load(Ordering::Relaxed));
}

#[derive(Default)]
struct FailAfterModel {
    saw_end: AtomicBool,
    saw_cancel: AtomicBool,
}

#[async_trait]
impl Hook for FailAfterModel {
    async fn after_llm_call(
        &self,
        _run: &RunContext,
        _request: &LlmRequest,
        _response: &LlmResponse,
    ) -> Result<(), BoxError> {
        Err("primary hook failure".into())
    }

    async fn on_run_end(
        &self,
        run: &RunContext,
        outcome: Result<&RunOutput, &Error>,
    ) -> Result<(), BoxError> {
        let error = outcome.unwrap_err();
        assert!(matches!(
            error,
            Error::Hook {
                stage: "after_llm_call",
                ..
            }
        ));
        assert_eq!(error.source().unwrap().to_string(), "primary hook failure");
        let entries = run.tape.entries().await?;
        assert_eq!(
            audit_data(&entries),
            &json!({
                "run_id": run.run_id, "status": "error", "steps": 1,
                "usage": {"input_tokens": 3, "output_tokens": 2}, "last_input_tokens": 3,
                "error": error.to_string()
            })
        );
        self.saw_end.store(true, Ordering::Relaxed);
        Err("secondary hook failure".into())
    }

    fn on_run_cancel(&self, _: &RunContext) {
        self.saw_cancel.store(true, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn hook_failure_aborts_and_run_end_observes_the_original_error() {
    let hook = Arc::new(FailAfterModel::default());
    let later_cancelled = Arc::new(AtomicBool::new(false));
    let later = {
        let later_cancelled = later_cancelled.clone();
        ObserveRunCancel(move |_: &RunContext| later_cancelled.store(true, Ordering::Relaxed))
    };
    let agent = Agent::builder(ScriptedModel::new([reply("unused", vec![])]))
        .hook(hook.clone())
        .hook(Arc::new(later))
        .build();
    let tape = agent.tape("hook-error");
    let error = agent
        .run(&tape, "Prompt", RunOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.source().unwrap().to_string(), "primary hook failure");
    assert!(hook.saw_end.load(Ordering::Relaxed));
    assert!(!hook.saw_cancel.load(Ordering::Relaxed));
    assert!(later_cancelled.load(Ordering::Relaxed));
    assert_eq!(tape.entries().await.unwrap().len(), 2);
}

#[tokio::test]
async fn default_runs_keep_working_past_one_hundred_steps() {
    let model = ScriptedModel::new(
        (1..=125)
            .map(|step| {
                reply(
                    "",
                    vec![call(&step.to_string(), "work", json!({"step": step}))],
                )
            })
            .chain([reply("Finished", vec![])]),
    );
    let agent = Agent::builder(model.clone())
        .tool(named("work", "Example tool"))
        .build();
    let tape = agent.tape("long-run");
    let output = agent
        .run(&tape, "Finish every step", RunOptions::default())
        .await
        .unwrap();

    assert_eq!((output.text.as_str(), output.steps), ("Finished", 126));
    assert!(
        model
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| !request.disable_tool_calls)
    );
    let entries = tape.entries().await.unwrap();
    assert_eq!(audit_data(&entries)["steps"], 126);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(&entry.kind,
                EntryKind::Message(Message::Tool(result)) if !result.is_error
            ))
            .count(),
        125
    );
}

#[tokio::test]
async fn disabling_tools_in_a_hook_records_denials_without_calling_before_tool_hooks() {
    struct DisableFirstStep;

    #[async_trait]
    impl Hook for DisableFirstStep {
        async fn before_llm_call(
            &self,
            run: &RunContext,
            request: &mut LlmRequest,
        ) -> Result<Option<String>, BoxError> {
            request.disable_tool_calls = run.step == 1;
            Ok(None)
        }
    }

    let calls = [
        call("first", "work", json!({})),
        call("second", "other", json!({})),
    ];
    let model = ScriptedModel::new([reply("", calls.to_vec()), reply("Finished", vec![])]);
    let log = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::builder(model.clone())
        .tool(tool("work", "Do work", json!({}), |_, _| async {
            panic!("disabled tool ran");
        }))
        .hook(Arc::new(DisableFirstStep))
        .hook(Arc::new(ToolHook {
            phase: Phase::Observe,
            log: log.clone(),
        }))
        .build();
    let tape = agent.tape("disabled");
    let mut events = Vec::new();
    let output = agent
        .run(
            &tape,
            "Prompt",
            RunOptions {
                on_event: Some(&mut |event| events.push(event)),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!((output.text.as_str(), output.steps), ("Finished", 2));
    assert_eq!(
        *log.lock().unwrap(),
        ["Observe after first", "Observe after second"]
    );
    let [first_result, second_result] = calls.each_ref().map(|call| {
        result(
            call,
            "tool calls are disabled for this step; reply directly in text",
            true,
        )
    });
    assert_eq!(
        events,
        [
            RunEvent::ToolStart(calls[0].clone()),
            RunEvent::ToolStart(calls[1].clone()),
            RunEvent::ToolEnd(first_result.clone()),
            RunEvent::ToolEnd(second_result.clone()),
        ]
    );
    let entries = tape.entries().await.unwrap();
    let requests = model.requests.lock().unwrap();
    assert!(requests[0].disable_tool_calls);
    assert!(!requests[1].disable_tool_calls);
    for (index, result) in [first_result, second_result].into_iter().enumerate() {
        let message = Message::Tool(result);
        assert_eq!(entries[2 + index].kind, EntryKind::Message(message.clone()));
        assert_eq!(requests[1].messages[2 + index], message);
    }
}

#[tokio::test]
async fn a_tool_call_on_the_final_step_is_recorded_but_not_executed() {
    let first_call = call("first", "work", json!({}));
    let last_call = call("last", "work", json!({}));
    let model = ScriptedModel::new([
        reply("", vec![first_call.clone()]),
        reply("Still working", vec![last_call.clone()]),
    ]);
    let executions = Arc::new(AtomicUsize::new(0));
    let tool_executions = executions.clone();
    let hook_log = Arc::new(Mutex::new(Vec::new()));
    let agent = Agent::builder(model.clone())
        .max_steps(2)
        .tool(tool("work", "Do work", json!({}), move |_, _| {
            tool_executions.fetch_add(1, Ordering::Relaxed);
            async { Ok("worked".into()) }
        }))
        .hook(Arc::new(ToolHook {
            phase: Phase::Observe,
            log: hook_log.clone(),
        }))
        .build();
    let tape = agent.tape("limit");
    let mut events = Vec::new();
    let error = agent
        .run(
            &tape,
            "Loop",
            RunOptions {
                on_event: Some(&mut |event| events.push(event)),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(error, Error::MaxSteps { limit: 2 }));
    assert_eq!(executions.load(Ordering::Relaxed), 1);
    assert_eq!(
        *hook_log.lock().unwrap(),
        ["Observe before first", "Observe after first"]
    );
    let first_result = result(&first_call, "worked", false);
    assert_eq!(
        events,
        [
            RunEvent::ToolStart(first_call),
            RunEvent::ToolEnd(first_result.clone())
        ]
    );
    let entries = tape.entries().await.unwrap();
    assert_eq!(entries.len(), 5);
    assert_eq!(
        entries[2].kind,
        EntryKind::Message(Message::Tool(first_result))
    );
    assert!(matches!(
        &entries[3].kind,
        EntryKind::Message(Message::Assistant(message))
            if message.content == "Still working" && message.tool_calls == [last_call]
    ));
    assert_eq!(audit_data(&entries)["status"], "error");
    assert_eq!(audit_data(&entries)["steps"], 2);
    assert_eq!(audit_data(&entries)["error"], error.to_string());
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .system
            .starts_with("This is the last step allowed")
    );
}

#[tokio::test]
async fn the_final_step_keeps_tool_definitions_and_returns_a_text_wrap_up() {
    let model = ScriptedModel::new([
        reply("", vec![call("first", "work", json!({}))]),
        reply("Findings so far", vec![]),
    ]);
    let source = StepSource::new(vec![vec![named("extra", "from source")]]);
    let agent = Agent::builder(model.clone())
        .system_prompt("Be concise")
        .max_steps(2)
        .tool(named("work", "static"))
        .tool_source(source.clone())
        .build();
    let tape = agent.tape("wrap-up");
    let output = agent
        .run(&tape, "Do work", RunOptions::default())
        .await
        .unwrap();

    assert_eq!(output.text, "Findings so far");
    assert_eq!(output.steps, 2);
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    let entries = tape.entries().await.unwrap();
    assert_eq!(audit_data(&entries)["status"], "ok");
    assert_eq!(audit_data(&entries)["steps"], 2);

    let requests = model.requests.lock().unwrap();
    let [first, last] = requests.as_slice() else {
        panic!("expected two model requests");
    };
    assert!(!first.disable_tool_calls);
    assert_eq!(first.system, "Be concise");
    assert_eq!(
        tool_names(first),
        [("work", "static"), ("extra", "from source")]
    );
    assert!(last.disable_tool_calls);
    assert_eq!(last.tools, first.tools);
    assert_eq!(
        last.system,
        "Be concise\n\nThis is the last step allowed for this request, so tool calls are disabled. Do not call tools. Reply now from what you have already done: give your findings and conclusions so far, and say what remains unfinished so the user can ask you to continue."
    );
}

#[tokio::test]
async fn a_zero_step_limit_never_calls_the_model() {
    let model = ScriptedModel::new([]);
    let agent = Agent::builder(model.clone()).max_steps(0).build();
    let tape = agent.tape("no-steps");
    let error = agent
        .run(&tape, "Hello", RunOptions::default())
        .await
        .unwrap_err();

    assert!(matches!(error, Error::MaxSteps { limit: 0 }));
    assert!(model.requests.lock().unwrap().is_empty());
}

#[derive(Default)]
struct RejectEvents(InMemoryTapeStore);

#[async_trait]
impl TapeStore for RejectEvents {
    async fn append(
        &self,
        tape: &str,
        kind: EntryKind,
        meta: Value,
    ) -> Result<TapeEntry, BoxError> {
        if matches!(kind, EntryKind::Event { .. }) {
            return Err("audit storage unavailable".into());
        }
        self.0.append(tape, kind, meta).await
    }

    async fn read(&self, tape: &str) -> Result<Vec<TapeEntry>, BoxError> {
        self.0.read(tape).await
    }
}

#[tokio::test]
async fn audit_write_failure_keeps_the_original_outcome() {
    let model = ScriptedModel::new([
        reply("Success", vec![]),
        Reply {
            outcome: Err(io::Error::other("model offline").into()),
            deltas: vec![],
        },
    ]);
    let agent = Agent::builder(model)
        .store(Arc::new(RejectEvents::default()))
        .build();
    let tape = agent.tape("best-effort");
    assert_eq!(
        agent
            .run(&tape, "First", RunOptions::default())
            .await
            .unwrap()
            .text,
        "Success"
    );
    let error = agent
        .run(&tape, "Second", RunOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Model(_)));
    assert_eq!(error.source().unwrap().to_string(), "model offline");
    assert_eq!(tape.entries().await.unwrap().len(), 3);
}

#[tokio::test]
async fn tools_run_concurrently_and_record_results_in_call_order() {
    let (signal, wait) = oneshot::channel();
    let signal = Mutex::new(Some(signal));
    let wait = Mutex::new(Some(wait));
    let fast_finished = Arc::new(AtomicBool::new(false));
    let slow = tool("slow", "Wait for fast", json!({}), move |_, _| {
        let wait = wait.lock().unwrap().take().unwrap();
        async move {
            wait.await?;
            Ok("slow completed".into())
        }
    });
    let fast = {
        let fast_finished = fast_finished.clone();
        tool("fast", "Unblock slow", json!({}), move |_, _| {
            let signal = signal.lock().unwrap().take().unwrap();
            let fast_finished = fast_finished.clone();
            async move {
                fast_finished.store(true, Ordering::Relaxed);
                signal.send(()).unwrap();
                Ok("fast completed".into())
            }
        })
    };
    let slow_call = call("first", "slow", json!({}));
    let fast_call = call("second", "fast", json!({}));
    let model = ScriptedModel::new([
        reply("", vec![slow_call.clone(), fast_call.clone()]),
        reply("Finished both", vec![]),
    ]);
    let agent = Agent::builder(model).tool(slow).tool(fast).build();
    let tape = agent.tape("parallel");
    let mut run = Box::pin(agent.run(&tape, "Parallel work", RunOptions::default()));
    let first_poll = poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx))).await;
    assert!(
        fast_finished.load(Ordering::Relaxed),
        "fast tool must run while slow is pending"
    );
    let output = match first_poll {
        Poll::Ready(output) => output,
        Poll::Pending => run.await,
    }
    .unwrap();
    assert_eq!(output.text, "Finished both");
    let entries = tape.entries().await.unwrap();
    assert_eq!(
        entries[2].kind,
        EntryKind::Message(Message::Tool(result(&slow_call, "slow completed", false)))
    );
    assert_eq!(
        entries[3].kind,
        EntryKind::Message(Message::Tool(result(&fast_call, "fast completed", false)))
    );
}

struct MarkDrop(Arc<AtomicBool>);

impl Drop for MarkDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn aborting_a_run_drops_pending_tools_before_cancelling_and_repairs_context() {
    let interrupted = call("stop", "wait", json!({}));
    let model = ScriptedModel::new([
        reply("", vec![interrupted.clone()]),
        reply("Resumed", vec![]),
    ]);
    let dropped = Arc::new(AtomicBool::new(false));
    let cancellations = Arc::new(Mutex::new(Vec::new()));
    let hook = {
        let cancellations = cancellations.clone();
        let dropped = dropped.clone();
        ObserveRunCancel(move |run: &RunContext| {
            cancellations
                .lock()
                .unwrap()
                .push((run.step, dropped.load(Ordering::Relaxed)));
        })
    };
    let wait = {
        let dropped = dropped.clone();
        tool("wait", "Wait indefinitely", json!({}), move |_, _| {
            let dropped = dropped.clone();
            async move {
                let _guard = MarkDrop(dropped);
                pending::<Result<String, ToolError>>().await
            }
        })
    };
    let agent = Agent::builder(model.clone())
        .tool(wait)
        .hook(Arc::new(hook))
        .build();
    let tape = agent.tape("cancelled");
    let (abort, registration) = AbortHandle::new_pair();
    let mut run = Box::pin(Abortable::new(
        agent.run(&tape, "Start", RunOptions::default()),
        registration,
    ));
    assert!(
        poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx)))
            .await
            .is_pending()
    );
    abort.abort();
    assert!(run.await.is_err());
    assert_eq!(*cancellations.lock().unwrap(), [(1, true)]);
    assert_eq!(tape.entries().await.unwrap().len(), 2);

    assert_eq!(
        agent
            .run(&tape, "Resume", RunOptions::default())
            .await
            .unwrap()
            .text,
        "Resumed"
    );
    assert_eq!(*cancellations.lock().unwrap(), [(1, true)]);
    let requests = model.requests.lock().unwrap();
    assert_eq!(
        requests[1].messages[2..],
        [
            Message::Tool(result(
                &interrupted,
                "tool call interrupted: no result recorded",
                true
            )),
            Message::User("Resume".into()),
        ]
    );
}

#[tokio::test]
async fn a_handoff_tool_changes_the_next_model_context_from_tape() {
    let model = ScriptedModel::new([
        reply("", vec![call("handoff", "handoff", json!({}))]),
        reply("Next phase", vec![]),
    ]);
    let handoff = tool(
        "handoff",
        "Start a new phase",
        json!({}),
        |ctx, _| async move {
            ctx.run.tape.handoff("next", json!({"done": true})).await?;
            Ok("phase changed".into())
        },
    );
    let agent = Agent::builder(model.clone()).tool(handoff).build();
    let tape = agent.tape("handoff");
    agent
        .run(&tape, "Begin", RunOptions::default())
        .await
        .unwrap();

    assert_eq!(
        model.requests.lock().unwrap()[1].messages,
        [Message::User("[handoff: next]\n{\"done\":true}".into())]
    );
    let entries = tape.entries().await.unwrap();
    assert!(matches!(entries[2].kind, EntryKind::Anchor { .. }));
    assert!(matches!(
        entries[3].kind,
        EntryKind::Message(Message::Tool(_))
    ));
}

/// A tool that answers with its name and description.
fn named(name: &str, description: &str) -> Arc<dyn Tool> {
    let answer = format!("{name}: {description}");
    tool(name, description, json!({"type": "object"}), move |_, _| {
        let answer = answer.clone();
        async move { Ok(answer) }
    })
}

/// Returns the tools listed for each step, repeating the last list, and counts its calls.
struct StepSource {
    steps: Vec<Vec<Arc<dyn Tool>>>,
    calls: AtomicUsize,
}

impl StepSource {
    fn new(steps: Vec<Vec<Arc<dyn Tool>>>) -> Arc<Self> {
        Arc::new(Self {
            steps,
            calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl ToolSource for StepSource {
    async fn tools(&self, run: &RunContext) -> Result<Vec<Arc<dyn Tool>>, BoxError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let index = (run.step - 1).min(self.steps.len() - 1);
        Ok(self.steps[index].clone())
    }
}

fn tool_names(request: &LlmRequest) -> Vec<(&str, &str)> {
    request
        .tools
        .iter()
        .map(|spec| (spec.name.as_str(), spec.description.as_str()))
        .collect()
}

#[tokio::test]
async fn tool_sources_extend_each_step_after_the_static_tools() {
    let zeta = call("zeta", "zeta", json!({}));
    let beta = call("beta", "beta", json!({}));
    let echo = call("echo", "echo", json!({}));
    let model = ScriptedModel::new([
        reply("", vec![zeta.clone()]),
        reply("", vec![beta.clone(), echo.clone()]),
        reply("Done", vec![]),
    ]);
    let first = StepSource::new(vec![
        vec![named("zeta", "first")],
        vec![
            named("zeta", "first"),
            named("echo", "first"),
            named("beta", "first"),
        ],
    ]);
    let second = StepSource::new(vec![vec![
        named("beta", "second"),
        named("gamma", "second"),
    ]]);
    let agent = Agent::builder(model.clone())
        .tool(named("echo", "static"))
        .tool_source(first.clone())
        .tool(named("alpha", "static"))
        .tool_source(second.clone())
        .build();
    let tape = agent.tape("sources");
    agent.run(&tape, "Go", RunOptions::default()).await.unwrap();

    let requests = model.requests.lock().unwrap().clone();
    assert_eq!(
        tool_names(&requests[0]),
        [
            ("alpha", "static"),
            ("echo", "static"),
            ("zeta", "first"),
            ("beta", "second"),
            ("gamma", "second"),
        ]
    );
    assert_eq!(
        tool_names(&requests[1]),
        [
            ("alpha", "static"),
            ("echo", "static"),
            ("zeta", "first"),
            ("beta", "first"),
            ("gamma", "second"),
        ]
    );
    assert_eq!(requests[2].tools, requests[1].tools);
    assert_eq!(first.calls.load(Ordering::SeqCst), 3);
    assert_eq!(second.calls.load(Ordering::SeqCst), 3);
    let results = tape
        .entries()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|entry| match entry.kind {
            EntryKind::Message(Message::Tool(result)) => Some(result),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        results,
        [
            result(&zeta, "zeta: first", false),
            result(&beta, "beta: first", false),
            result(&echo, "echo: static", false),
        ]
    );
}

#[tokio::test]
async fn a_step_runs_only_the_source_tools_it_listed() {
    let first = call("first", "mounted", json!({}));
    let second = call("second", "mounted", json!({}));
    let model = ScriptedModel::new([
        reply("", vec![first.clone()]),
        reply("", vec![second.clone()]),
        reply("Done", vec![]),
    ]);
    let source = StepSource::new(vec![vec![named("mounted", "source")], vec![]]);
    let agent = Agent::builder(model.clone()).tool_source(source).build();
    let tape = agent.tape("dropped");
    agent.run(&tape, "Go", RunOptions::default()).await.unwrap();

    let requests = model.requests.lock().unwrap().clone();
    assert_eq!(tool_names(&requests[0]), [("mounted", "source")]);
    assert!(requests[1].tools.is_empty());
    let entries = tape.entries().await.unwrap();
    let results = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message(Message::Tool(result)) => Some(result.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        results,
        [
            result(&first, "mounted: source", false),
            result(&second, "unknown tool 'mounted'", true),
        ]
    );
}

struct FailingSource;

#[async_trait]
impl ToolSource for FailingSource {
    async fn tools(&self, _: &RunContext) -> Result<Vec<Arc<dyn Tool>>, BoxError> {
        Err("catalog unavailable".into())
    }
}

#[tokio::test]
async fn a_failing_tool_source_stops_the_run_before_the_model_call() {
    let model = ScriptedModel::new([]);
    let agent = Agent::builder(model.clone())
        .tool_source(Arc::new(FailingSource))
        .build();
    let tape = agent.tape("failing");
    let error = agent
        .run(&tape, "Go", RunOptions::default())
        .await
        .unwrap_err();

    assert!(matches!(error, Error::ToolSource(_)));
    assert_eq!(
        error.to_string(),
        "tool source failed (catalog unavailable)"
    );
    assert_eq!(error.source().unwrap().to_string(), "catalog unavailable");
    assert!(model.requests.lock().unwrap().is_empty());
    let entries = tape.entries().await.unwrap();
    let data = audit_data(&entries);
    assert_eq!(data["status"], "error");
    assert_eq!(data["error"], "tool source failed (catalog unavailable)");
}
