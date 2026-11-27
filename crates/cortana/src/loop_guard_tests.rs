use std::sync::atomic::{AtomicUsize, Ordering};

use cortana_core::{
    Agent, AssistantMessage, Delta, EntryKind, InMemoryTapeStore, Message, Model, RunOptions, Tape,
    tool,
};
use serde_json::json;

use super::*;

fn call(step: usize, operation: usize) -> ToolCall {
    ToolCall {
        id: format!("call-{step}"),
        name: "work".into(),
        arguments: json!({"operation": operation}),
    }
}

fn response(calls: Vec<ToolCall>) -> LlmResponse {
    LlmResponse {
        message: AssistantMessage {
            tool_calls: calls,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn request() -> LlmRequest {
    LlmRequest {
        system: String::new(),
        messages: Vec::new(),
        user_images: Default::default(),
        tools: Vec::new(),
        disable_tool_calls: false,
    }
}

#[test]
fn call_fingerprints_normalize_nested_object_keys_preserving_array_order() {
    let value = |json| serde_json::from_str(json).unwrap();
    let mut first = call(1, 1);
    first.arguments = value(r#"{"outer":[{"b":true,"a":false},2],"other":null}"#);
    let mut reordered = call(2, 1);
    reordered.arguments = value(r#"{"other":null,"outer":[{"a":false,"b":true},2]}"#);
    assert_eq!(
        calls_hash(&[first.clone()]),
        calls_hash(&[reordered.clone()])
    );

    reordered.arguments = value(r#"{"other":null,"outer":[2,{"a":false,"b":true}]}"#);
    assert_ne!(calls_hash(&[first]), calls_hash(&[reordered]));
}

struct Harness {
    guard: LoopGuard,
    run: RunContext,
}

impl Harness {
    fn new() -> Self {
        Self {
            guard: LoopGuard::wrap_up(),
            run: RunContext {
                run_id: "run-1".into(),
                tape: Tape::new("tape", Arc::new(InMemoryTapeStore::default())),
                step: 1,
                state: Arc::default(),
            },
        }
    }

    async fn start_step(&self) -> LlmRequest {
        let mut request = request();
        assert_eq!(
            self.guard
                .before_llm_call(&self.run, &mut request)
                .await
                .unwrap(),
            None,
        );
        request
    }

    async fn work_step(&mut self, operation: usize, content: &str, is_error: bool) -> LlmRequest {
        let request = self.start_step().await;
        let call = call(self.run.step, operation);
        let response = response(vec![call.clone()]);
        self.guard
            .after_llm_call(&self.run, &request, &response)
            .await
            .unwrap();
        self.guard
            .after_tool_call(
                &self.run,
                &call,
                &ToolResult {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    content: content.into(),
                    is_error,
                    images: Vec::new(),
                },
            )
            .await
            .unwrap();
        self.run.step += 1;
        request
    }
}

#[tokio::test]
async fn all_supported_stuck_patterns_nudge_then_escalate_if_repeated() {
    let cases = [
        (
            "identical tool and result",
            vec![(1, "same output", false); 4],
        ),
        (
            "identical calls with changing errors",
            vec![
                (1, "error 1", true),
                (1, "error 2", true),
                (1, "error 3", true),
                (1, "error 4", true),
            ],
        ),
        (
            "two-step cycle",
            [(1, "A", false), (2, "B", false)].repeat(3),
        ),
        (
            "three-step cycle",
            [(1, "A", false), (2, "B", false), (3, "C", false)].repeat(3),
        ),
        (
            "all errors",
            (1..=8).map(|op| (op, "failed", true)).collect(),
        ),
    ];
    for (name, steps) in cases {
        let mut harness = Harness::new();
        for &(operation, result, error) in &steps {
            let request = harness.work_step(operation, result, error).await;
            assert!(request.system.is_empty(), "{name} triggered too soon");
        }
        for (index, &(operation, result, error)) in steps.iter().enumerate() {
            let request = harness.work_step(operation, result, error).await;
            assert_eq!(
                request.system,
                if index == 0 { NUDGE } else { "" },
                "{name}"
            );
            assert!(!request.disable_tool_calls, "{name}");
        }
        let wrap_up = harness.start_step().await;
        assert!(wrap_up.disable_tool_calls, "{name} did not escalate");
        assert_eq!(wrap_up.system, WRAP_UP, "{name}");
    }
}

#[tokio::test]
async fn diverse_calls_and_changing_results_keep_making_progress_past_120_steps() {
    let mut harness = Harness::new();
    for step in 1..=140 {
        let operation = step / 10;
        let request = harness
            .work_step(operation, &format!("observed state {step}"), step % 5 == 0)
            .await;
        assert!(
            request.system.is_empty(),
            "unexpected guard action before step {step}"
        );
        assert!(!request.disable_tool_calls);
    }
    assert!(harness.start_step().await.system.is_empty());
    let states = harness.guard.states.lock().unwrap();
    assert_eq!(states["tape"].recent.len(), 16);
}

#[tokio::test]
async fn three_healthy_steps_allow_a_new_nudge_in_the_same_run() {
    let mut harness = Harness::new();
    for _ in 0..4 {
        harness.work_step(1, "repeating", false).await;
    }
    for operation in 2..=4 {
        let request = harness.work_step(operation, "new progress", false).await;
        assert_eq!(request.system, if operation == 2 { NUDGE } else { "" });
    }
    for _ in 0..4 {
        let request = harness.work_step(5, "stuck again", false).await;
        assert!(request.system.is_empty());
    }
    let request = harness.start_step().await;
    assert_eq!(request.system, NUDGE);
    assert!(!request.disable_tool_calls);
}

#[tokio::test]
async fn switching_to_a_new_two_step_cycle_after_a_nudge_escalates_instead_of_resetting() {
    let mut harness = Harness::new();
    for _ in 0..4 {
        harness.work_step(1, "repeating", false).await;
    }
    let cycle = [(2, "A", false), (3, "B", false)].repeat(3);
    for (index, &(operation, result, error)) in cycle.iter().enumerate() {
        let request = harness.work_step(operation, result, error).await;
        assert_eq!(request.system, if index == 0 { NUDGE } else { "" });
        assert!(!request.disable_tool_calls);
    }
    let wrap_up = harness.start_step().await;
    assert!(wrap_up.disable_tool_calls);
    assert_eq!(wrap_up.system, WRAP_UP);
}

#[tokio::test]
async fn parallel_batches_ignore_call_ids_and_order_and_count_all_results() {
    let mut harness = Harness::new();
    for step in 1..=4 {
        let mut calls = vec![call(step, 1), call(step + 20, 2)];
        if step % 2 == 0 {
            calls.reverse();
        }
        let request = harness.start_step().await;
        assert!(request.system.is_empty());
        harness
            .guard
            .after_llm_call(&harness.run, &request, &response(calls.clone()))
            .await
            .unwrap();
        for call in calls {
            let is_error = call.arguments["operation"] == 2;
            let result = ToolResult {
                call_id: call.id.clone(),
                name: call.name.clone(),
                content: if is_error { "failed" } else { "verified" }.into(),
                is_error,
                images: Vec::new(),
            };
            harness
                .guard
                .after_tool_call(&harness.run, &call, &result)
                .await
                .unwrap();
        }
        harness.run.step += 1;
    }
    assert_eq!(
        harness.guard.states.lock().unwrap()["tape"].consecutive_error_steps,
        0
    );
    assert_eq!(harness.start_step().await.system, NUDGE);
}

#[tokio::test]
async fn a_new_run_reuses_the_tape_slot_and_only_its_end_removes_it() {
    let mut harness = Harness::new();
    for _ in 0..4 {
        harness.work_step(1, "repeating", false).await;
    }
    assert_eq!(harness.start_step().await.system, NUDGE);

    let cancelled = harness.run.clone();
    harness.run.run_id = "run-2".into();
    harness.run.step = 1;
    assert!(harness.start_step().await.system.is_empty());

    let outcome = Error::MaxSteps { limit: 0 };
    harness
        .guard
        .on_run_end(&cancelled, Err(&outcome))
        .await
        .unwrap();
    {
        let states = harness.guard.states.lock().unwrap();
        assert_eq!(states.len(), 1);
        assert_eq!(states["tape"].run_id, "run-2");
        assert!(!states["tape"].nudged);
    }
    harness
        .guard
        .on_run_end(&harness.run, Err(&outcome))
        .await
        .unwrap();
    assert!(harness.guard.states.lock().unwrap().is_empty());
}

struct RepeatingModel {
    obeys_disable_tools: bool,
    requests: Mutex<Vec<bool>>,
}

#[async_trait]
impl Model for RepeatingModel {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let mut requests = self.requests.lock().unwrap();
        requests.push(request.disable_tool_calls);
        if request.disable_tool_calls && self.obeys_disable_tools {
            return Ok(LlmResponse {
                message: AssistantMessage {
                    content: "Work is blocked".into(),
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        assert!(requests.len() <= 10, "loop guard did not stop the run");
        Ok(response(vec![call(requests.len(), 1)]))
    }
}

fn agent(model: Arc<RepeatingModel>, guard: LoopGuard, calls: Arc<AtomicUsize>) -> Agent {
    Agent::builder(model)
        .tool(tool("work", "Do work", json!({}), move |_, _| {
            calls.fetch_add(1, Ordering::Relaxed);
            async { Ok("same result".into()) }
        }))
        .hook(guard.hook())
        .build()
}

#[tokio::test]
async fn wrap_up_returns_model_text_or_falls_back_after_two_ignored_requests() {
    for (obeys_disable_tools, text, steps, disabled_requests) in [
        (true, "Work is blocked", 9, 1),
        (false, STUCK_FALLBACK_REPLY, 11, 2),
    ] {
        let calls = Arc::new(AtomicUsize::new(0));
        let model = Arc::new(RepeatingModel {
            obeys_disable_tools,
            requests: Mutex::default(),
        });
        let agent = agent(model.clone(), LoopGuard::wrap_up(), calls.clone());
        let tape = agent.tape("tape");
        let output = agent
            .run(&tape, "Goal", RunOptions::default())
            .await
            .unwrap();
        assert_eq!((output.text.as_str(), output.steps), (text, steps));
        assert_eq!(calls.load(Ordering::Relaxed), 8);
        {
            let requests = model.requests.lock().unwrap();
            assert_eq!(requests.len(), 8 + disabled_requests);
            assert_eq!(&requests[..8], &[false; 8]);
            assert!(requests[8..].iter().all(|disabled| *disabled));
        }
        let denied = tape
            .entries()
            .await
            .unwrap()
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.kind, EntryKind::Message(Message::Tool(result)) if result.is_error
                        && result.content.contains("tool calls are disabled")
                )
            })
            .count();
        assert_eq!(denied, if obeys_disable_tools { 0 } else { 2 });
    }
}

#[tokio::test]
async fn fail_policy_aborts_before_the_next_model_call_after_persistent_stalling() {
    let calls = Arc::new(AtomicUsize::new(0));
    let model = Arc::new(RepeatingModel {
        obeys_disable_tools: false,
        requests: Mutex::default(),
    });
    let agent = agent(model.clone(), LoopGuard::fail(), calls.clone());
    let tape = agent.tape("dream");
    let error = agent
        .run(&tape, "Review memories", RunOptions::default())
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::Hook { stage: "before_llm_call", source }
        if source.to_string() == STUCK_DREAM)
    );
    assert_eq!(*model.requests.lock().unwrap(), [false; 8]);
    assert_eq!(calls.load(Ordering::Relaxed), 8);
}
