use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use cortana_core::{
    Agent, AssistantMessage, BoxError, Context, Delta, EntryKind, Hook, Image, LastAnchor,
    LlmRequest, LlmResponse, Message, Model, RunContext, RunOptions, Tape, TapeEntry, ToolCall,
    ToolResult,
};
use serde_json::{Value, json};

const INPUT: &str = "Follow up";

#[derive(Default)]
struct Recorder(Mutex<Option<LlmRequest>>);

#[async_trait]
impl Model for Recorder {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        *self.0.lock().unwrap() = Some(request.clone());
        Ok(LlmResponse::default())
    }
}

impl Recorder {
    async fn run(&self, agent: &Agent, tape: &Tape) -> LlmRequest {
        agent.run(tape, INPUT, RunOptions::default()).await.unwrap();
        self.0.lock().unwrap().take().unwrap()
    }
}

fn image(data: &str) -> Image {
    Image {
        mime_type: "image/png".into(),
        data: data.into(),
    }
}

struct AttachImages;

#[async_trait]
impl Hook for AttachImages {
    async fn before_llm_call(
        &self,
        _: &RunContext,
        request: &mut LlmRequest,
    ) -> Result<Option<String>, BoxError> {
        for (index, message) in request.messages.iter_mut().enumerate() {
            match message {
                Message::Tool(result) => result.images.push(image("tool image")),
                Message::User(text) if text == INPUT => {
                    request
                        .user_images
                        .insert(index, vec![image("owner image")]);
                }
                Message::User(text) if text.starts_with("[handoff:") => {
                    request
                        .user_images
                        .insert(index, vec![image("handoff image")]);
                }
                _ => {}
            }
        }
        Ok(None)
    }
}

fn step(output: &str) -> [Message; 2] {
    [
        Message::Assistant(AssistantMessage {
            tool_calls: vec![ToolCall {
                id: "reused".into(),
                name: "work".into(),
                arguments: json!({}),
            }],
            ..Default::default()
        }),
        Message::Tool(ToolResult {
            call_id: "reused".into(),
            name: "work".into(),
            content: output.into(),
            is_error: false,
            images: Vec::new(),
        }),
    ]
}

async fn record(tape: &Tape, message: Message) -> u64 {
    tape.append(EntryKind::Message(message), Value::Null)
        .await
        .unwrap()
        .id
}

async fn checkpoint(tape: &Tape, tail_from_id: Option<u64>) {
    tape.handoff("compact", json!({
        "v": 2,
        "pinned": {"goal":"Review results", "goal_source":null, "directives":[], "facts":[], "next_directive_id":1, "next_fact_id":1},
        "progress": {"completed":[], "ruled_out":[], "open_questions":[], "next_step":"Keep reviewing"},
        "coverage": {
            "generation":1, "tape":tape.name(), "covered_from_id":1, "covered_through_id":1,
            "tail_from_id":tail_from_id, "omitted_entries":1, "omitted_images":0
        }
    })).await.unwrap();
}

pub(super) async fn assert_default_replay(hook: Arc<dyn Hook>) {
    let model = Arc::new(Recorder::default());
    let agent = Agent::builder(model.clone())
        .hook(Arc::new(AttachImages))
        .hook(hook)
        .build();
    for with_checkpoint in [false, true] {
        let tape = agent.tape(if with_checkpoint {
            "checkpoint"
        } else {
            "prune"
        });
        let tail = step("Verbatim result");
        if with_checkpoint {
            record(&tape, Message::User("Covered by checkpoint".into())).await;
            let tail_from_id = record(&tape, tail[0].clone()).await;
            record(&tape, tail[1].clone()).await;
            checkpoint(&tape, Some(tail_from_id)).await;
        }
        let output = "x".repeat(1_300);
        let [assistant, result] = step(&output);
        record(&tape, assistant.clone()).await;
        let id = record(&tape, result).await;
        if !with_checkpoint {
            tape.event(
                "compact_prune",
                json!({"tape":tape.name(), "through_entry_id":id}),
            )
            .await
            .unwrap();
        }

        let request = model.run(&agent, &tape).await;
        let start = if with_checkpoint {
            let Message::User(handoff) = &request.messages[0] else {
                panic!("missing handoff")
            };
            assert!(handoff.starts_with("[handoff: compact | gen=1"));
            assert!(handoff.contains("Next step: Keep reviewing"));
            assert_eq!(request.messages[1..3], tail);
            assert_eq!(request.user_images[&0], [image("handoff image")]);
            3
        } else {
            0
        };
        let [
            actual_assistant,
            Message::Tool(result),
            Message::User(input),
        ] = &request.messages[start..]
        else {
            panic!("unexpected post-anchor messages");
        };
        assert_eq!(*actual_assistant, assistant);
        assert_eq!(input, INPUT);
        assert_eq!(result.call_id, "reused");
        assert_eq!(result.images, [image("tool image")]);
        assert_eq!(request.user_images.len(), 1 + usize::from(with_checkpoint));
        assert_eq!(request.user_images[&(start + 2)], [image("owner image")]);
        if with_checkpoint {
            assert_eq!(result.content, output);
        } else {
            assert!(result.content.starts_with("[tool output omitted:"));
            assert!(result.content.contains(&format!(
                "transcript_read(tape=\"prune\", from={id}, limit=1)"
            )));
        }
    }
}

struct CustomContext;

impl Context for CustomContext {
    fn messages(&self, entries: &[TapeEntry]) -> Vec<Message> {
        let mut messages = LastAnchor.messages(entries);
        if let Some(Message::User(input)) = messages.last_mut() {
            input.push_str(" (custom context)");
        }
        messages
    }
}

pub(super) async fn assert_custom_context(hook: Arc<dyn Hook>) {
    let model = Arc::new(Recorder::default());
    let agent = Agent::builder(model.clone())
        .context(Arc::new(CustomContext))
        .hook(hook)
        .build();
    let tape = agent.tape("custom");
    record(&tape, Message::User("Covered by checkpoint".into())).await;
    checkpoint(&tape, None).await;
    let request = model.run(&agent, &tape).await;
    let [Message::User(handoff), Message::User(input)] = request.messages.as_slice() else {
        panic!("unexpected custom context messages");
    };
    assert!(handoff.starts_with("[handoff: compact]\n{"));
    assert_eq!(input, &format!("{INPUT} (custom context)"));
}
