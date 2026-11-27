use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use cortana_core::{
    Agent, AssistantMessage, BoxError, Delta, EntryKind, Error, Hook, InMemoryTapeStore,
    LlmRequest, LlmResponse, Message, Model, RunContext, RunOptions, Tape, ToolCall, ToolResult,
    Usage, tool,
};
use cortana_topic::{Compactor, JudgeKind, Topics, TopicsConfig};
use serde_json::{Value, json};

struct Script {
    replies: Mutex<VecDeque<Result<LlmResponse, &'static str>>>,
    requests: Mutex<Vec<LlmRequest>>,
}

impl Script {
    fn new(replies: impl IntoIterator<Item = Result<LlmResponse, &'static str>>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into_iter().collect()),
            requests: Mutex::default(),
        })
    }
}

#[async_trait]
impl Model for Script {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        self.requests.lock().unwrap().push(request.clone());
        Ok(self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected model call")?)
    }
}

fn reply(text: &str) -> LlmResponse {
    LlmResponse {
        message: AssistantMessage {
            content: text.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn work(step: usize, text: &str, input_tokens: u64) -> LlmResponse {
    LlmResponse {
        message: AssistantMessage {
            content: text.into(),
            tool_calls: vec![ToolCall {
                id: format!("call-{step}"),
                name: "work".into(),
                arguments: json!({"step":step}),
            }],
            ..Default::default()
        },
        usage: Usage {
            input_tokens,
            output_tokens: 0,
        },
    }
}

fn agent(main: Arc<Script>, summarizer: Arc<Script>, context_tokens: usize, system: &str) -> Agent {
    Agent::builder(main)
        .system_prompt(system)
        .tool(tool("work", "Do useful work", json!({}), |_, _| async {
            Ok("ok".into())
        }))
        .hook(Compactor::new(summarizer, context_tokens).hook())
        .build()
}

fn transcript(request: &LlmRequest) -> &str {
    assert!(request.tools.is_empty());
    assert!(request.disable_tool_calls);
    let [Message::User(text)] = request.messages.as_slice() else {
        panic!("expected checkpoint transcript");
    };
    text
}

#[tokio::test]
async fn byte_budget_compacts_and_adds_a_continuation_prompt_once() {
    let progress = "Verified /work/report.md and job ID 40. Checked the fallback and ruled it out.";
    let main = Script::new([
        Ok(work(1, &progress.repeat(2), 0)),
        Ok(work(2, "", 0)),
        Ok(reply("Done")),
    ]);
    let summary = Script::new([Ok(reply(
        "  Job 40 verified. Next check the deployment log.  ",
    ))]);
    let agent = agent(main.clone(), summary.clone(), 40, "Persona");
    let tape = agent.tape("chat");
    let output = agent
        .run(&tape, "Find job 40", RunOptions::default())
        .await
        .unwrap();
    assert_eq!((output.text.as_str(), output.steps), ("Done", 3));
    let entries = tape.entries().await.unwrap();
    assert_eq!(
        entries[3].kind,
        EntryKind::Anchor {
            name: "compact".into(),
            state: json!("Job 40 verified. Next check the deployment log."),
        }
    );
    assert_eq!(entries[3].meta, json!({"run_id":output.run_id}));
    assert!(matches!(
        &entries[2].kind,
        EntryKind::Message(Message::Tool(_))
    ));

    let summaries = summary.requests.lock().unwrap();
    let [request] = summaries.as_slice() else {
        panic!("expected one checkpoint")
    };
    assert!(request.system.contains("interjections"));
    assert!(request.system.contains("failed attempts"));
    assert!(request.system.contains("concrete next step"));
    let input = transcript(request);
    assert!(input.contains("Owner: Find job 40"));
    assert!(input.contains(progress));
    assert!(input.contains("Tool result work: ok"));
    let requests = main.requests.lock().unwrap();
    assert_eq!(requests[0].system, "Persona");
    assert!(
        requests[1]
            .system
            .contains("compacted into a checkpoint during this run")
    );
    assert!(
        matches!(&requests[1].messages[..], [Message::User(summary)] if
            summary.starts_with("[handoff: compact]") && summary.contains("deployment log")
        )
    );
    assert_eq!(requests[2].system, "Persona");
}

#[tokio::test]
async fn reported_input_usage_can_trigger_compaction_below_the_byte_budget() {
    let main = Script::new([
        Ok(work(1, "A verified fact with some context", 51)),
        Ok(reply("Done")),
    ]);
    let summary = Script::new([Ok(reply("Verified fact"))]);
    let agent = agent(main, summary.clone(), 50, "Persona");
    let tape = agent.tape("usage");
    agent
        .run(&tape, "Goal", RunOptions::default())
        .await
        .unwrap();
    let calls = summary.requests.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(transcript(&calls[0]).contains("A verified fact"));
}

#[tokio::test]
async fn large_system_and_checkpoint_wait_for_enough_new_work() {
    let persona = "Large system prompt.".repeat(400);
    let main = Script::new([
        Ok(work(1, &"New progress.".repeat(110), 5_000)),
        Ok(work(2, "Short result", 5_000)),
        Ok(work(3, "Short result", 5_000)),
        Ok(reply("Done")),
    ]);
    let summary = Script::new([Ok(reply(&"Long checkpoint.".repeat(300)))]);
    let agent = agent(main.clone(), summary.clone(), 400, &persona);
    let tape = agent.tape("large-state");
    tape.handoff("compact", json!("Previous information.".repeat(300)))
        .await
        .unwrap();
    agent
        .run(&tape, "Goal", RunOptions::default())
        .await
        .unwrap();
    assert_eq!(summary.requests.lock().unwrap().len(), 1);
    let requests = main.requests.lock().unwrap();
    assert_eq!(requests[0].system, persona);
    assert!(
        requests[1]
            .system
            .contains("compacted into a checkpoint during this run")
    );
    assert_eq!(requests[2].system, persona);
    assert_eq!(requests[3].system, persona);
}

#[tokio::test]
async fn a_run_start_checkpoint_does_not_trigger_another_summary_at_step_one() {
    struct RunStartCompact(Topics);

    #[async_trait]
    impl Hook for RunStartCompact {
        async fn on_run_start(&self, run: &RunContext, input: &str) -> Result<(), BoxError> {
            self.0.compact_with_input(run, input).await
        }
    }

    let store = Arc::new(InMemoryTapeStore::default());
    let main = Script::new([Ok(reply("Done"))]);
    let summarizer = Script::new([Ok(reply(&"Large checkpoint.".repeat(250)))]);
    let in_run = Script::new([]);
    let topics = Topics::new(
        store.clone(),
        TopicsConfig::new(
            Script::new([]),
            JudgeKind::OpenAi,
            Script::new([]),
            summarizer.clone(),
            40,
        ),
    );
    let agent = Agent::builder(main)
        .store(store)
        .hook(Arc::new(RunStartCompact(topics)))
        .hook(Compactor::new(in_run.clone(), 40).hook())
        .build();
    let tape = agent.tape("chat");
    tape.append(
        EntryKind::Message(Message::Assistant(
            reply(&"Earlier work.".repeat(20)).message,
        )),
        Value::Null,
    )
    .await
    .unwrap();
    agent
        .run(&tape, "Follow up", RunOptions::default())
        .await
        .unwrap();
    assert_eq!(summarizer.requests.lock().unwrap().len(), 1);
    assert!(in_run.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_and_blank_checkpoints_retry_four_steps_later_without_stopping() {
    let main = Script::new(
        (1..=9)
            .map(|step| Ok(work(step, &"Progress.".repeat(20), 0)))
            .chain([Ok(reply("Done"))]),
    );
    let summary = Script::new([
        Err("model unavailable"),
        Ok(reply(" \n ")),
        Ok(reply("Checkpoint")),
    ]);
    let agent = agent(main.clone(), summary.clone(), 40, "Persona");
    let tape = agent.tape("cooldown");
    let output = agent
        .run(&tape, "Goal", RunOptions::default())
        .await
        .unwrap();
    assert_eq!(output.steps, 10);
    let summaries = summary.requests.lock().unwrap();
    assert_eq!(summaries.len(), 3);
    for (request, last_step) in summaries.iter().zip([1, 5, 9]) {
        let input = transcript(request);
        assert!(input.contains(&format!("Tool call work: {{\"step\":{last_step}}}")));
        assert!(!input.contains(&format!("Tool call work: {{\"step\":{}}}", last_step + 1)));
    }
    let requests = main.requests.lock().unwrap();
    assert!(
        requests[..9]
            .iter()
            .all(|request| request.system == "Persona")
    );
    assert!(
        requests[9]
            .system
            .contains("compacted into a checkpoint during this run")
    );
}

#[tokio::test]
async fn a_new_run_on_the_same_tape_does_not_inherit_the_cancelled_runs_cooldown() {
    let summary = Script::new([Err("model unavailable"), Ok(reply("Recovered checkpoint"))]);
    let compactor = Compactor::new(summary.clone(), 40);
    let tape = Tape::new("task", Arc::new(InMemoryTapeStore::default()));
    record(
        &tape,
        Message::Assistant(reply(&"Earlier progress. ".repeat(12)).message),
    )
    .await;
    let cancelled = RunContext {
        run_id: "cancelled".into(),
        tape,
        step: 2,
        state: Arc::default(),
    };
    compactor.on_step_start(&cancelled).await.unwrap();
    let resumed = RunContext {
        run_id: "resumed".into(),
        step: 1,
        ..cancelled.clone()
    };
    compactor.on_step_start(&resumed).await.unwrap();
    compactor
        .on_run_end(&cancelled, Err(&Error::MaxSteps { limit: 2 }))
        .await
        .unwrap();

    let mut request = LlmRequest {
        system: "Persona".into(),
        messages: Vec::new(),
        user_images: Default::default(),
        tools: Vec::new(),
        disable_tool_calls: false,
    };
    compactor
        .before_llm_call(&resumed, &mut request)
        .await
        .unwrap();
    assert!(
        request
            .system
            .contains("compacted into a checkpoint during this run")
    );
    assert_eq!(summary.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn resumed_run_clips_an_oversized_utf8_tool_result_and_keeps_the_goal_and_latest_steps() {
    let main = Script::new([Ok(reply("Done"))]);
    let summary = Script::new([Ok(reply("Checkpoint for resumed work"))]);
    let agent = agent(main.clone(), summary.clone(), 24_000, "Persona");
    let tape = agent.tape("task");
    tape.handoff(
        "compact",
        json!("Previous checkpoint with exact job ID abc"),
    )
    .await
    .unwrap();
    record(&tape, Message::User("Complete the original task".into())).await;
    for step in 1..=4 {
        let assistant = work(step, "", 0).message;
        let call_id = assistant.tool_calls[0].id.clone();
        record(&tape, Message::Assistant(assistant)).await;
        let content = if step == 1 {
            format!(
                "huge result beginning {} huge result end",
                "🦀".repeat(100_000)
            )
        } else {
            format!("verified record {step}")
        };
        record(
            &tape,
            Message::Tool(ToolResult {
                call_id,
                name: "work".into(),
                content,
                is_error: false,
                images: Vec::new(),
            }),
        )
        .await;
    }
    let output = agent
        .run(&tape, "Resume the task", RunOptions::default())
        .await
        .unwrap();
    let entries = tape.entries().await.unwrap();
    let summaries = summary.requests.lock().unwrap();
    let input = transcript(&summaries[0]);
    assert!(input.len() <= 24_000 * 4);
    assert!(input.contains("Previous summary: Previous checkpoint with exact job ID abc"));
    assert!(input.contains("Owner: Complete the original task"));
    assert!(input.contains("huge result beginning"));
    assert!(!input.contains("huge result end"));
    assert!(input.contains("🦀"));
    assert!(input.contains("[clipped]"));
    for step in 2..=4 {
        assert!(input.contains(&format!("verified record {step}")));
    }
    assert!(entries.iter().any(|entry| {
        entry.meta["run_id"] == output.run_id
            && matches!(&entry.kind, EntryKind::Anchor { name, .. } if name == "compact")
    }));
    assert!(
        main.requests.lock().unwrap()[0]
            .system
            .contains("compacted into a checkpoint during this run")
    );
}

#[tokio::test]
async fn compact_with_input_clips_oversized_tool_output_within_the_summary_budget() {
    let store = Arc::new(InMemoryTapeStore::default());
    let summarizer = Script::new([Ok(reply("Bounded run-start summary"))]);
    let topics = Topics::new(
        store.clone(),
        TopicsConfig::new(
            Script::new([]),
            JudgeKind::OpenAi,
            Script::new([]),
            summarizer.clone(),
            24_000,
        ),
    );
    let tape = Tape::new("chat~t1", store);
    tape.handoff(
        "compact",
        json!("Previous checkpoint with exact job ID xyz"),
    )
    .await
    .unwrap();
    record(&tape, Message::User("Complete the original task".into())).await;
    for step in 1..=4 {
        let assistant = work(step, "", 0).message;
        let call_id = assistant.tool_calls[0].id.clone();
        record(&tape, Message::Assistant(assistant)).await;
        let content = if step == 1 {
            format!(
                "huge result beginning {} huge result end",
                "🦀".repeat(100_000)
            )
        } else {
            format!("verified record {step}")
        };
        record(
            &tape,
            Message::Tool(ToolResult {
                call_id,
                name: "work".into(),
                content,
                is_error: false,
                images: Vec::new(),
            }),
        )
        .await;
    }
    let run = RunContext {
        run_id: "start".into(),
        tape: tape.clone(),
        step: 1,
        state: Arc::default(),
    };
    topics.compact_with_input(&run, "Follow up").await.unwrap();

    let entries = tape.entries().await.unwrap();
    let summaries = summarizer.requests.lock().unwrap();
    assert_eq!(summaries.len(), 1);
    let input = transcript(&summaries[0]);
    assert!(input.len() <= 24_000 * 4);
    assert!(input.contains("Previous summary: Previous checkpoint with exact job ID xyz"));
    assert!(input.contains("Owner: Complete the original task"));
    assert!(input.contains("huge result beginning"));
    assert!(!input.contains("huge result end"));
    assert!(input.contains("🦀"));
    assert!(input.contains("[clipped]"));
    for step in 2..=4 {
        assert!(input.contains(&format!("verified record {step}")));
    }
    assert!(matches!(
        entries.last().map(|entry| &entry.kind),
        Some(EntryKind::Anchor { name, state }) if name == "compact" && state == &json!("Bounded run-start summary")
    ));
}

async fn record(tape: &Tape, message: Message) {
    tape.append(EntryKind::Message(message), Value::Null)
        .await
        .unwrap();
}
