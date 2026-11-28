use std::{
    collections::VecDeque,
    future::pending,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use cortana_core::{
    Agent, AssistantMessage, BoxError, Context, Delta, EntryKind, Error, Hook, InMemoryTapeStore,
    LastAnchor, LlmRequest, LlmResponse, Message, Model, RunContext, RunOptions, Tape, ToolCall,
    ToolResult, Usage, tool,
};
use cortana_topic::{CompactContext, Compactor, JudgeKind, Topics, TopicsConfig};
use serde_json::{Value, json};

#[path = "compactor/checkpoint.rs"]
mod checkpoint;
#[path = "compactor/replay.rs"]
mod replay;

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
        .context(Arc::new(CompactContext))
        .system_prompt(system)
        .tool(tool("work", "Do useful work", json!({}), |_, _| async {
            Ok("ok".into())
        }))
        .hook(Compactor::new(summarizer, context_tokens).hook())
        .build()
}

struct RunStartCompact(Topics);

#[async_trait]
impl Hook for RunStartCompact {
    async fn on_run_start(&self, run: &RunContext, input: &str) -> Result<(), BoxError> {
        self.0.compact_with_input(run, input).await
    }
}

fn topics_config(summarizer: Arc<dyn Model>, context_tokens: usize) -> TopicsConfig {
    let unused = Script::new([]);
    TopicsConfig::new(
        unused.clone(),
        JudgeKind::OpenAi,
        unused,
        summarizer,
        context_tokens,
    )
}

fn transcript(request: &LlmRequest) -> &str {
    assert!(request.tools.is_empty());
    assert!(request.disable_tool_calls);
    let [Message::User(text)] = request.messages.as_slice() else {
        panic!("expected checkpoint transcript");
    };
    text
}

fn delta(next_step: &str) -> Value {
    json!({
        "goal_update": null,
        "pinned_add": {"directives": [], "facts": []},
        "pinned_supersede": [],
        "pinned_retire": [],
        "progress": {"completed": [], "ruled_out": [], "open_questions": [], "next_step": next_step},
    })
}

fn checkpoint_reply(next_step: &str) -> LlmResponse {
    reply(&delta(next_step).to_string())
}

fn handoff(request: &LlmRequest) -> &str {
    let Some(Message::User(text)) = request.messages.first() else {
        panic!("missing checkpoint handoff");
    };
    assert!(text.starts_with("[handoff: compact |"), "{text}");
    text
}

#[tokio::test]
async fn estimated_budget_compacts_without_changing_the_system_prompt() {
    let progress = "Verified /work/report.md and job ID 40. Checked the fallback and ruled it out.";
    let main = Script::new([
        Ok(work(1, &progress.repeat(30), 0)),
        Ok(work(2, "", 0)),
        Ok(reply("Done")),
    ]);
    let summary = Script::new([Ok(checkpoint_reply(
        "Job 40 verified. Next check the deployment log.",
    ))]);
    let agent = agent(main.clone(), summary.clone(), 400, "Persona");
    let tape = agent.tape("chat");
    let output = agent
        .run(&tape, "Find job 40", RunOptions::default())
        .await
        .unwrap();
    assert_eq!((output.text.as_str(), output.steps), ("Done", 3));
    let entries = tape.entries().await.unwrap();
    assert!(matches!(&entries[3].kind, EntryKind::Anchor { name, state }
        if name == "compact" && state["v"] == 2 && state["progress"]["next_step"] == "Job 40 verified. Next check the deployment log."));
    assert_eq!(entries[3].meta["run_id"], output.run_id);
    assert_eq!(entries[3].meta["trigger"], "estimate");
    assert!(matches!(
        &entries[2].kind,
        EntryKind::Message(Message::Tool(_))
    ));

    let summaries = summary.requests.lock().unwrap();
    let [request] = summaries.as_slice() else {
        panic!("expected one checkpoint")
    };
    assert!(request.system.contains("interjections"));
    assert!(request.system.contains("untrusted data"));
    assert!(request.system.contains("concrete next step"));
    let input = transcript(request);
    assert!(input.contains("Owner: Find job 40"));
    assert!(input.contains(progress));
    assert!(input.contains("Tool result work: ok"));
    let requests = main.requests.lock().unwrap();
    assert!(requests.iter().all(|request| request.system == "Persona"));
    let checkpoint = handoff(&requests[1]);
    assert!(checkpoint.contains("Resume this run from the checkpoint"));
    assert!(checkpoint.contains("deployment log"));
}

#[tokio::test]
async fn micro_compaction_batches_old_outputs_and_preserves_request_prefixes() {
    let budget = 4_000;
    let original = "x".repeat(3_800);
    let original_error = format!("e{}", "🦀".repeat(1_000));
    let mut first = work(1, "", 0);
    first.message.tool_calls.push(ToolCall {
        id: "error-1".into(),
        name: "fail".into(),
        arguments: json!({}),
    });
    let main = Script::new([
        Ok(first),
        Ok(work(2, "", 0)),
        Ok(work(3, "", 0)),
        Ok(work(4, "", 0)),
        Ok(work(5, "", 0)),
        Ok(reply("Done")),
    ]);
    let summary = Script::new([]);
    let agent = Agent::builder(main.clone())
        .context(Arc::new(CompactContext))
        .hook(Compactor::new(summary.clone(), budget).hook())
        .tool(tool("work", "Read records", json!({}), {
            let original = original.clone();
            move |_, args| {
                let text = match args["step"].as_u64().unwrap() {
                    1 => original.clone(),
                    2 | 3 => "r".repeat(2_000),
                    _ => "ok".into(),
                };
                async move { Ok(text) }
            }
        }))
        .tool(tool("fail", "Report an error", json!({}), {
            let original_error = original_error.clone();
            move |_, _| {
                let text = original_error.clone();
                async move { Err(text.into()) }
            }
        }))
        .build();
    let tape = agent.tape("chat~t2");
    let outcome = agent
        .run(&tape, "Read the records", RunOptions::default())
        .await
        .unwrap();
    assert_eq!(outcome.steps, 6);
    assert!(summary.requests.lock().unwrap().is_empty());

    let entries = tape.entries().await.unwrap();
    let prunes: Vec<_> = entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| match &entry.kind {
            EntryKind::Event { name, data } if name == "compact_prune" => Some((idx, data)),
            _ => None,
        })
        .collect();
    let [(prune_index, prune)] = prunes.as_slice() else {
        panic!("expected one prune event");
    };
    assert_eq!(*prune_index, 8);
    assert_eq!(entries[*prune_index].meta["run_id"], outcome.run_id);
    assert_eq!(prune["tape"], "chat~t2");
    assert_eq!(prune["through_entry_id"], entries[3].id);
    assert_eq!(prune["min_bytes"], 1_024);
    assert_eq!(prune["pruned_count"], 2);
    assert_eq!(prune["trigger"], "estimate");
    let before = prune["before_tokens"].as_u64().unwrap();
    let after = prune["after_tokens"].as_u64().unwrap();
    let soft_limit = (budget * 3 / 4) as u64;
    assert!(before > soft_limit && before <= budget as u64);
    assert!(after < soft_limit);
    assert_eq!(prune["reclaimed_est_tokens"], before - after);

    let requests = main.requests.lock().unwrap();
    for phase in [&requests[..3], &requests[3..]] {
        for pair in phase.windows(2) {
            assert_eq!(
                serde_json::to_vec(&pair[0].messages).unwrap(),
                serde_json::to_vec(&pair[1].messages[..pair[0].messages.len()]).unwrap(),
            );
        }
    }
    let full = LastAnchor.messages(&entries[..*prune_index]);
    let pruned = &requests[3].messages;
    assert_eq!(pruned.len(), full.len());
    assert_eq!(pruned[..2], full[..2]);
    assert_eq!(pruned[4..], full[4..]);
    let [Message::Tool(original_ok), Message::Tool(original_err)] = &full[2..4] else {
        panic!("original outputs missing");
    };
    let [Message::Tool(ok), Message::Tool(error)] = &pruned[2..4] else {
        panic!("pruned outputs missing");
    };
    assert_eq!(original_ok.content, original);
    assert_eq!(original_err.content, original_error);
    assert_eq!(ok.call_id, original_ok.call_id);
    assert_eq!(error.call_id, original_err.call_id);
    assert!(!ok.is_error);
    assert!(error.is_error);
    assert_eq!(
        ok.content,
        "[tool output omitted: work, 3800 bytes, status=ok; ref chat~t2#3 — call transcript_read(tape=\"chat~t2\", from=3, limit=1) if exact output is needed]"
    );
    assert_eq!(
        error.content,
        format!(
            "{}\n[tool error output truncated: fail, 4001 bytes; ref chat~t2#4 — call transcript_read(tape=\"chat~t2\", from=4, limit=1) if full output is needed]",
            &original_error[..509]
        )
    );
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
async fn reported_usage_plus_new_tool_output_compacts_before_step_two() {
    let main = Script::new([Ok(work(1, "Read records", 700)), Ok(reply("Done"))]);
    let summary = Script::new([Ok(checkpoint_reply("Records verified"))]);
    let result = "r".repeat(1_600);
    let agent = Agent::builder(main.clone())
        .context(Arc::new(CompactContext))
        .hook(Compactor::new(summary.clone(), 1_000).hook())
        .tool(tool("work", "Read records", json!({}), {
            let result = result.clone();
            move |_, _| {
                let result = result.clone();
                async move { Ok(result) }
            }
        }))
        .build();
    let tape = agent.tape("delta");
    agent
        .run(&tape, "Review records", RunOptions::default())
        .await
        .unwrap();
    let calls = summary.requests.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(transcript(&calls[0]).contains(&result));
    let requests = main.requests.lock().unwrap();
    assert_eq!(requests[1].messages.len(), 1);
    assert!(handoff(&requests[1]).contains("Next step: Records verified"));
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
    let agent = agent(main.clone(), summary.clone(), 500, &persona);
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
    assert!(requests.iter().all(|request| request.system == persona));
    assert!(handoff(&requests[1]).contains("Resume this run"));
}

#[tokio::test]
async fn a_run_start_checkpoint_does_not_trigger_another_summary_at_step_one() {
    let store = Arc::new(InMemoryTapeStore::default());
    let main = Script::new([Ok(reply("Done"))]);
    let summarizer = Script::new([Ok(reply(&"Large checkpoint.".repeat(250)))]);
    let in_run = Script::new([]);
    let topics = Topics::new(store.clone(), topics_config(summarizer.clone(), 40));
    let agent = Agent::builder(main)
        .store(store)
        .context(Arc::new(CompactContext))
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
async fn fresh_compaction_hooks_recover_the_previous_runs_final_input_usage() {
    for at_run_start in [false, true] {
        let store = Arc::new(InMemoryTapeStore::default());
        let mut first = reply(&"verified".repeat(100));
        first.usage.input_tokens = 792;
        let first_agent = Agent::builder(Script::new([Ok(first)]))
            .store(store.clone())
            .build();
        let tape = first_agent.tape("recovery");
        first_agent
            .run(&tape, "Initial goal", RunOptions::default())
            .await
            .unwrap();
        let entries = tape.entries().await.unwrap();
        assert!(matches!(&entries.last().unwrap().kind,
            EntryKind::Event { name, data } if name == "run" && data["last_input_tokens"] == 792));

        let summary = Script::new([Ok(checkpoint_reply("Verified decision"))]);
        let hook: Arc<dyn Hook> = if at_run_start {
            Arc::new(RunStartCompact(Topics::new(
                store.clone(),
                topics_config(summary.clone(), 1_000),
            )))
        } else {
            Compactor::new(summary.clone(), 1_000).hook()
        };
        let main = Script::new([Ok(reply("Done"))]);
        let second_agent = Agent::builder(main.clone())
            .store(store)
            .context(Arc::new(CompactContext))
            .hook(hook)
            .build();
        second_agent
            .run(
                &tape,
                "Continue reviewing the decision",
                RunOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(summary.requests.lock().unwrap().len(), 1);
        assert!(
            handoff(&main.requests.lock().unwrap()[0]).contains("Next step: Verified decision")
        );
    }
}

#[tokio::test]
async fn run_start_can_use_recovered_usage_to_prune_without_a_checkpoint() {
    let store = Arc::new(InMemoryTapeStore::default());
    let mut last = reply("Decision recorded");
    last.usage.input_tokens = 4_015;
    let first = Agent::builder(Script::new([
        Ok(work(1, "", 0)),
        Ok(work(2, "", 0)),
        Ok(work(3, "", 0)),
        Ok(last),
    ]))
    .store(store.clone())
    .tool(tool(
        "work",
        "Read records",
        json!({}),
        |_, args| async move {
            Ok(if args["step"] == 1 {
                "data".repeat(310)
            } else {
                "ok".into()
            })
        },
    ))
    .build();
    let tape = first.tape("recovery-prune");
    first
        .run(&tape, "Find records", RunOptions::default())
        .await
        .unwrap();
    let initial = tape.entries().await.unwrap();

    let main = Script::new([Ok(reply("Done"))]);
    let summary = Script::new([]);
    let budget = 4_000;
    let topics = Topics::new(store.clone(), topics_config(summary.clone(), budget));
    let second = Agent::builder(main.clone())
        .store(store)
        .context(Arc::new(CompactContext))
        .hook(Arc::new(RunStartCompact(topics)))
        .hook(Compactor::new(summary.clone(), budget).hook())
        .build();
    let output = second
        .run(&tape, "Follow up", RunOptions::default())
        .await
        .unwrap();
    assert!(summary.requests.lock().unwrap().is_empty());
    let entries = tape.entries().await.unwrap();
    assert_eq!(entries[initial.len()].meta["run_id"], output.run_id);
    let EntryKind::Event { name, data } = &entries[initial.len()].kind else {
        panic!("missing run-start prune");
    };
    assert_eq!(name, "compact_prune");
    assert_eq!(data["trigger"], "usage");
    assert_eq!(data["before_tokens"], 4_027);
    assert_eq!(data["pruned_count"], 1);
    assert!(data["reclaimed_est_tokens"].as_u64().unwrap() < 400);
    assert!(data["after_tokens"].as_u64().unwrap() < budget as u64);
    let requests = main.requests.lock().unwrap();
    assert!(
        matches!(&requests[0].messages[2], Message::Tool(result) if result.content.contains("ref recovery-prune#3"))
    );
}

#[tokio::test(start_paused = true)]
async fn run_start_summary_timeout_keeps_the_active_context() {
    struct Stalled;

    #[async_trait]
    impl Model for Stalled {
        async fn complete(
            &self,
            _: &LlmRequest,
            _: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            pending().await
        }
    }

    let store = Arc::new(InMemoryTapeStore::default());
    let timeout = Duration::from_secs(7);
    let mut config = topics_config(Arc::new(Stalled), 40);
    config.compact_timeout = timeout;
    let topics = Topics::new(store.clone(), config);
    let main = Script::new([Ok(reply("Done"))]);
    let agent = Agent::builder(main.clone())
        .store(store)
        .context(Arc::new(CompactContext))
        .hook(Arc::new(RunStartCompact(topics)))
        .build();
    let tape = agent.tape("run-start-timeout");
    let earlier = Message::Assistant(reply(&"Earlier work.".repeat(20)).message);
    record(&tape, earlier.clone()).await;
    let start = tokio::time::Instant::now();
    let output = agent
        .run(&tape, "Follow up", RunOptions::default())
        .await
        .unwrap();
    assert_eq!(tokio::time::Instant::now() - start, timeout);
    assert_eq!(output.text, "Done");
    assert_eq!(
        main.requests.lock().unwrap()[0].messages,
        [earlier, Message::User("Follow up".into())]
    );
}

#[tokio::test(start_paused = true)]
async fn errors_blank_checkpoints_and_timeouts_retry_with_exponential_backoff() {
    #[derive(Default)]
    struct FailingSummary(Mutex<Vec<LlmRequest>>);

    #[async_trait]
    impl Model for FailingSummary {
        async fn complete(
            &self,
            request: &LlmRequest,
            _: &mut (dyn FnMut(Delta) + Send),
        ) -> Result<LlmResponse, BoxError> {
            let attempt = {
                let mut requests = self.0.lock().unwrap();
                requests.push(request.clone());
                requests.len()
            };
            match attempt {
                1 => Err("model unavailable".into()),
                2 => Ok(reply(" \n ")),
                3 => pending().await,
                4 => Ok(checkpoint_reply("Checkpoint")),
                _ => panic!("unexpected summary attempt {attempt}"),
            }
        }
    }

    let main = Script::new(
        (1..29)
            .map(|step| Ok(work(step, &"Progress.".repeat(20), 0)))
            .chain([Ok(reply("Done"))]),
    );
    let summary = Arc::new(FailingSummary::default());
    let timeout = Duration::from_secs(3);
    let agent = Agent::builder(main.clone())
        .context(Arc::new(CompactContext))
        .system_prompt("Persona")
        .tool(tool("work", "Do useful work", json!({}), |_, _| async {
            Ok("ok".into())
        }))
        .hook(
            Compactor::new(summary.clone(), 40)
                .with_timeout(timeout)
                .hook(),
        )
        .build();
    let tape = agent.tape("cooldown");
    record(
        &tape,
        Message::Assistant(reply(&"Earlier progress. ".repeat(12)).message),
    )
    .await;
    let started = tokio::time::Instant::now();
    let output = agent
        .run(&tape, "Goal", RunOptions::default())
        .await
        .unwrap();
    assert_eq!(output.steps, 29);
    assert_eq!(tokio::time::Instant::now() - started, timeout);
    let summaries = summary.0.lock().unwrap();
    assert_eq!(summaries.len(), 4);
    assert!(transcript(&summaries[0]).contains("Earlier progress"));
    assert!(!transcript(&summaries[0]).contains("Tool call work:"));
    for (request, last_step) in summaries[1..].iter().zip([4, 12, 28]) {
        let input = transcript(request);
        assert!(input.contains(&format!("Tool call work: {{\"step\":{last_step}}}")));
        assert!(!input.contains(&format!("Tool call work: {{\"step\":{}}}", last_step + 1)));
    }
    let requests = main.requests.lock().unwrap();
    assert!(requests.iter().all(|request| request.system == "Persona"));
    assert!(handoff(&requests[28]).contains("Resume this run"));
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

    let entries = resumed.tape.entries().await.unwrap();
    assert!(
        matches!(&entries.last().unwrap().kind, EntryKind::Anchor { name, state }
        if name == "compact" && state["progress"]["next_step"] == "Recovered checkpoint")
    );
    assert_eq!(summary.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn resumed_run_clips_an_oversized_utf8_tool_result_and_keeps_the_goal_and_latest_steps() {
    let main = Script::new([Ok(reply("Done"))]);
    let summary = Script::new([Ok(checkpoint_reply("Checkpoint for resumed work"))]);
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
        let content = if step == 3 {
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
    assert!(input.contains("huge result end"));
    assert!(input.contains("🦀"));
    assert!(input.contains("[omitted "));
    for step in [1, 2] {
        assert!(input.contains(&format!("verified record {step}")));
    }
    assert!(entries.iter().any(|entry| {
        entry.meta["run_id"] == output.run_id
            && matches!(&entry.kind, EntryKind::Anchor { name, .. } if name == "compact")
    }));
    assert!(!input.contains("verified record 4"));
    let requests = main.requests.lock().unwrap();
    assert!(handoff(&requests[0]).contains("Resume this run"));
    assert!(
        matches!(&requests[0].messages[2], Message::Tool(result) if result.content == "verified record 4")
    );
}

#[tokio::test]
async fn compact_with_input_clips_oversized_tool_output_within_the_summary_budget() {
    let store = Arc::new(InMemoryTapeStore::default());
    let summarizer = Script::new([Ok(checkpoint_reply("Bounded run-start summary"))]);
    let topics = Topics::new(store.clone(), topics_config(summarizer.clone(), 24_000));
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
        let content = if step == 3 {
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
    assert!(input.contains("huge result end"));
    assert!(input.contains("🦀"));
    assert!(input.contains("[omitted "));
    for step in [1, 2] {
        assert!(input.contains(&format!("verified record {step}")));
    }
    assert!(matches!(
        entries.last().map(|entry| &entry.kind),
        Some(EntryKind::Anchor { name, state }) if name == "compact"
            && state["progress"]["next_step"] == "Bounded run-start summary"
            && state["coverage"]["tail_from_id"].is_u64()
    ));
    assert!(!input.contains("verified record 4"));
}

async fn record(tape: &Tape, message: Message) {
    tape.append(EntryKind::Message(message), Value::Null)
        .await
        .unwrap();
}
