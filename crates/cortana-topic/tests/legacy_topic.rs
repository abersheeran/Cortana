use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use cortana_core::{
    Agent, AssistantMessage, BoxError, Context, Delta, EntryKind, LlmRequest, LlmResponse, Message,
    Model, RunOptions, Tape, ToolCall, ToolResult,
};
use cortana_topic::{CompactContext, Topic};
use serde_json::{Value, json};

#[path = "compactor/replay.rs"]
mod replay;

type Reply = Result<&'static str, &'static str>;

struct Script {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<LlmRequest>>,
}

impl Script {
    fn new(replies: impl IntoIterator<Item = Reply>) -> Arc<Self> {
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
        let text = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected model call")?;
        Ok(LlmResponse {
            message: AssistantMessage {
                content: text.into(),
                ..Default::default()
            },
            ..Default::default()
        })
    }
}

fn agent(
    model: &Arc<Script>,
    judge: &Arc<Script>,
    summarizer: &Arc<Script>,
    context_tokens: usize,
) -> Agent {
    Agent::builder(model.clone())
        .hook(
            Topic {
                judge: judge.clone(),
                summarizer: summarizer.clone(),
                context_tokens,
            }
            .hook(),
        )
        .build()
}

async fn run(agent: &Agent, tape: &Tape, prompt: &str) -> String {
    agent
        .run(tape, prompt, RunOptions::default())
        .await
        .unwrap()
        .text
}

async fn record(tape: &Tape, message: Message) {
    tape.append(EntryKind::Message(message), Value::Null)
        .await
        .unwrap();
}

fn tool_call(arguments: Value) -> ToolCall {
    ToolCall {
        id: "call".into(),
        name: "lookup".into(),
        arguments,
    }
}

fn tool_result(content: &str) -> Message {
    Message::Tool(ToolResult {
        call_id: "call".into(),
        name: "lookup".into(),
        content: content.into(),
        is_error: false,
        images: Vec::new(),
    })
}

#[tokio::test]
async fn first_messages_and_task_boundaries_skip_the_judge() {
    let unused = Script::new([]);
    let main = Script::new([Ok("hello"), Ok("task done")]);
    let agent = agent(&main, &unused, &unused, 1);
    let chat = agent.tape("chat");
    assert_eq!(run(&agent, &chat, "First message").await, "hello");

    let task = agent.tape("task");
    record(&task, Message::User("previous occurrence".into())).await;
    task.handoff("task", Value::Null).await.unwrap();
    assert_eq!(run(&agent, &task, "Run the task again").await, "task done");
    assert!(unused.requests.lock().unwrap().is_empty());
    assert_eq!(
        main.requests.lock().unwrap()[1].messages,
        [Message::User("Run the task again".into())]
    );
}

#[tokio::test]
async fn new_topic_is_recorded_before_input_and_excludes_prior_messages() {
    let main = Script::new([Ok("old reply"), Ok("new reply"), Ok("follow-up reply")]);
    let judge = Script::new([Ok("  NeW because the subject changed"), Ok("continue")]);
    let agent = agent(&main, &judge, &Script::new([]), 100);
    let tape = agent.tape("chat");
    run(&agent, &tape, "Old topic").await;
    assert_eq!(run(&agent, &tape, "Unrelated message").await, "new reply");

    let entries = tape.entries().await.unwrap();
    assert_eq!(
        entries[0].kind,
        EntryKind::Message(Message::User("Old topic".into()))
    );
    assert!(matches!(&entries[3].kind, EntryKind::Anchor { name, state }
        if name == "topic" && state.as_str().is_some_and(|note| note.contains("minutes ago")
            && note.contains("transcript_search"))));
    assert_eq!(
        entries[4].kind,
        EntryKind::Message(Message::User("Unrelated message".into()))
    );
    assert_eq!(
        run(&agent, &tape, "Follow-up on new topic").await,
        "follow-up reply"
    );
    let requests = main.requests.lock().unwrap();
    assert!(
        matches!(&requests[1].messages[..], [Message::User(note), Message::User(prompt)]
        if note.starts_with("[handoff: topic]\n") && prompt == "Unrelated message")
    );
    let judge_requests = judge.requests.lock().unwrap();
    assert_eq!(judge_requests.len(), 2);
    assert!(
        matches!(&judge_requests[1].messages[..], [Message::User(excerpt)]
        if !excerpt.contains("Current topic summary:") && excerpt.contains("Owner: Unrelated message"))
    );
}

#[tokio::test]
async fn continued_topic_has_no_new_boundary() {
    let main = Script::new([Ok("reply")]);
    let judge = Script::new([Ok("cOnTiNuE\nThe request follows up")]);
    let agent = agent(&main, &judge, &Script::new([]), 100);
    let tape = agent.tape("chat");
    record(&tape, Message::User("Earlier message".into())).await;
    assert_eq!(run(&agent, &tape, "Follow-up").await, "reply");
    assert_eq!(
        main.requests.lock().unwrap()[0].messages,
        [
            Message::User("Earlier message".into()),
            Message::User("Follow-up".into()),
        ]
    );
    assert!(
        !tape
            .entries()
            .await
            .unwrap()
            .iter()
            .any(|entry| matches!(entry.kind, EntryKind::Anchor { .. }))
    );
}

#[tokio::test]
async fn judge_failures_and_unexpected_answers_continue_the_topic() {
    for answer in [Err("judge unavailable"), Ok("unrecognized verdict")] {
        let main = Script::new([Ok("reply")]);
        let judge = Script::new([answer]);
        let agent = agent(&main, &judge, &Script::new([]), 100);
        let tape = agent.tape("chat");
        record(&tape, Message::User("Earlier message".into())).await;
        assert_eq!(run(&agent, &tape, "Follow-up").await, "reply");
        assert_eq!(
            main.requests.lock().unwrap()[0].messages,
            [
                Message::User("Earlier message".into()),
                Message::User("Follow-up".into()),
            ]
        );
        assert!(
            !tape
                .entries()
                .await
                .unwrap()
                .iter()
                .any(|entry| matches!(entry.kind, EntryKind::Anchor { .. }))
        );
    }
}

#[tokio::test]
async fn judge_sees_bounded_recent_text_without_tool_payloads() {
    let judge = Script::new([Ok("continue")]);
    let main = Script::new([Ok("reply")]);
    let agent = agent(&main, &judge, &Script::new([]), 64_000);
    let tape = agent.tape("chat");
    record(&tape, Message::User("text before the anchor".into())).await;
    let summary = format!("A retained summary {} omitted summary", "草".repeat(1200));
    tape.handoff("compact", json!(summary)).await.unwrap();
    for i in 0..7 {
        let text = format!("message-{i} {} omitted message", "字".repeat(650));
        record(&tape, Message::User(text)).await;
    }
    record(
        &tape,
        Message::Assistant(AssistantMessage {
            content: "Recent reply".into(),
            tool_calls: vec![tool_call(json!("secret tool argument"))],
            provider_data: Some(json!("secret reasoning")),
        }),
    )
    .await;
    record(&tape, tool_result("secret tool result")).await;
    tape.event("audit", json!("secret event")).await.unwrap();
    let prompt = format!("Incoming message {} omitted prompt", "話".repeat(1100));
    run(&agent, &tape, &prompt).await;

    let requests = judge.requests.lock().unwrap();
    let [request] = requests.as_slice() else {
        panic!("expected one judge request")
    };
    assert!(request.system.contains("exactly one word: continue or new"));
    assert!(request.tools.is_empty());
    let [Message::User(excerpt)] = request.messages.as_slice() else {
        panic!("expected one excerpt")
    };
    assert!(excerpt.contains("Last message was 0 minutes ago."));
    assert!(excerpt.contains("A retained summary") && excerpt.contains("Cortana: Recent reply"));
    assert!(excerpt.contains("New message:\nIncoming message"));
    assert!(excerpt.chars().count() < 5700);
    assert!(excerpt.ends_with(&prompt.chars().take(1000).collect::<String>()));
    let lines: Vec<_> = excerpt
        .lines()
        .filter_map(|line| line.strip_prefix("Owner: "))
        .collect();
    assert_eq!(lines.len(), 5);
    for (i, line) in (2..7).zip(lines) {
        assert!(line.starts_with(&format!("message-{i} ")));
        assert_eq!(line.chars().count(), 600);
    }
    for excluded in ["text before the anchor", "omitted", "secret", "lookup"] {
        assert!(!excerpt.contains(excluded), "found {excluded}");
    }
}

#[tokio::test]
async fn oversized_legacy_summary_upgrades_to_v2_before_the_next_input() {
    let main = Script::new([Ok("reply")]);
    let judge = Script::new([Ok("continue")]);
    let summary = Script::new([Ok("  Keep the decision and open question.\n")]);
    let agent = agent(&main, &judge, &summary, 10);
    let tape = agent.tape("chat");
    record(&tape, Message::User("An earlier topic".into())).await;
    tape.handoff("compact", json!("Prior summary"))
        .await
        .unwrap();
    assert_eq!(
        CompactContext.messages(&tape.entries().await.unwrap()),
        [Message::User(
            "[handoff: compact]\n\"Prior summary\"".into()
        )]
    );
    record(&tape, Message::User("Remember Project Iris".into())).await;
    record(
        &tape,
        Message::Assistant(AssistantMessage {
            content: "I'll find the decision".into(),
            tool_calls: vec![tool_call(json!({"query": "Project Iris"}))],
            ..Default::default()
        }),
    )
    .await;
    record(&tape, tool_result(&"Decision: ship Friday. ".repeat(16))).await;
    assert_eq!(run(&agent, &tape, "Any open issues?").await, "reply");

    {
        let requests = summary.requests.lock().unwrap();
        let [request] = requests.as_slice() else {
            panic!("expected one summary request")
        };
        assert!(request.tools.is_empty());
        assert!(
            request.system.contains("open questions") && request.system.contains("untrusted data")
        );
        let [Message::User(transcript)] = request.messages.as_slice() else {
            panic!("expected one transcript")
        };
        for text in [
            "Previous summary: Prior summary",
            "Owner: Remember Project Iris",
            "Cortana: I'll find the decision",
            "Tool call lookup: {\"query\":\"Project Iris\"}",
            "Tool result lookup: Decision: ship Friday",
        ] {
            assert!(transcript.contains(text), "missing {text}");
        }
        assert!(
            !transcript.contains("An earlier topic") && !transcript.contains("Any open issues?")
        );
    }
    let entries = tape.entries().await.unwrap();
    assert!(matches!(&entries[5].kind, EntryKind::Anchor { name, state }
        if name == "compact" && state["v"] == 2
            && state["pinned"]["goal"] == "An earlier topic"
            && state["pinned"]["goal_source"] == "chat#1"
            && state["progress"]["next_step"] == "Keep the decision and open question."));
    assert_eq!(entries[5].meta["parse_fallback"], true);
    assert_eq!(
        entries[6].kind,
        EntryKind::Message(Message::User("Any open issues?".into()))
    );
    let requests = main.requests.lock().unwrap();
    assert!(
        matches!(&requests[0].messages[..], [Message::User(handoff), Message::User(input)]
        if handoff.starts_with("[handoff: compact | gen=1") && input == "Any open issues?")
    );
}

#[tokio::test]
async fn budget_counts_utf8_bytes_in_state_tool_payloads_and_new_input() {
    let large = "話".repeat(12);
    for field in ["state", "arguments", "result", "input"] {
        let main = Script::new([Ok("reply")]);
        let judge = Script::new([Ok("continue")]);
        let summary = Script::new([Ok("summary")]);
        let agent = agent(&main, &judge, &summary, 10);
        let tape = agent.tape("chat");
        if field == "state" {
            tape.handoff("compact", json!(large)).await.unwrap();
        }
        record(&tape, Message::User("Prior".into())).await;
        if field == "arguments" || field == "result" {
            let (arguments, result) = if field == "arguments" {
                (json!(&large), "OK")
            } else {
                (json!({}), large.as_str())
            };
            record(
                &tape,
                Message::Assistant(AssistantMessage {
                    tool_calls: vec![tool_call(arguments)],
                    ..Default::default()
                }),
            )
            .await;
            record(&tape, tool_result(result)).await;
        }
        let prompt = if field == "input" {
            &large
        } else {
            "Follow-up"
        };
        run(&agent, &tape, prompt).await;
        assert_eq!(
            summary.requests.lock().unwrap().len(),
            1,
            "missing {field} bytes"
        );
    }
}

#[tokio::test]
async fn unsuccessful_summarization_keeps_the_context_and_the_run_succeeds() {
    for answer in [Err("summarizer unavailable"), Ok(" \n")] {
        let main = Script::new([Ok("reply")]);
        let judge = Script::new([Ok("continue")]);
        let summary = Script::new([answer]);
        let agent = agent(&main, &judge, &summary, 1);
        let tape = agent.tape("chat");
        record(&tape, Message::User("Earlier message".into())).await;
        assert_eq!(run(&agent, &tape, "Follow-up").await, "reply");
        assert_eq!(summary.requests.lock().unwrap().len(), 1);
        assert_eq!(
            main.requests.lock().unwrap()[0].messages,
            [
                Message::User("Earlier message".into()),
                Message::User("Follow-up".into()),
            ]
        );
        assert!(
            !tape
                .entries()
                .await
                .unwrap()
                .iter()
                .any(|entry| matches!(entry.kind, EntryKind::Anchor { .. }))
        );
    }
}

#[tokio::test]
async fn judge_considers_a_summary_even_without_subsequent_messages() {
    let main = Script::new([Ok("reply")]);
    let judge = Script::new([Ok("continue")]);
    let agent = agent(&main, &judge, &Script::new([]), 100);
    let tape = agent.tape("chat");
    tape.handoff("compact", json!("Previous decision"))
        .await
        .unwrap();
    run(&agent, &tape, "Keep going").await;
    let requests = judge.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(matches!(&requests[0].messages[..], [Message::User(excerpt)]
        if excerpt.contains("Current topic summary:\nPrevious decision") && excerpt.contains("New message:\nKeep going")));
}

#[tokio::test]
async fn default_context_replays_compaction_and_preserves_earlier_attachments() {
    replay::assert_default_replay(
        Topic {
            judge: Script::new([Ok("continue"); 2]),
            summarizer: Script::new([]),
            context_tokens: 64_000,
        }
        .hook(),
    )
    .await;
}

#[tokio::test]
async fn topic_preserves_custom_context() {
    replay::assert_custom_context(
        Topic {
            judge: Script::new([Ok("continue")]),
            summarizer: Script::new([]),
            context_tokens: 64_000,
        }
        .hook(),
    )
    .await;
}
