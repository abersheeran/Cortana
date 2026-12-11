use std::sync::Arc;

use cortana_core::{AssistantMessage, InMemoryTapeStore, RunContext, Tape, ToolResult};

use super::*;

fn context() -> ToolContext {
    ToolContext {
        run: RunContext {
            run_id: "fixture".into(),
            tape: Tape::new("fixture", Arc::new(InMemoryTapeStore::default())),
            state: Arc::default(),
            step: 1,
        },
        call: call("current", "shell", json!({"command":"printf test"})),
    }
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

async fn user(ctx: &ToolContext, message: &str, meta: Value) -> u64 {
    ctx.run
        .tape
        .append(EntryKind::Message(Message::User(message.into())), meta)
        .await
        .unwrap()
        .id
}

async fn assistant(ctx: &ToolContext, tool_calls: Vec<ToolCall>) {
    ctx.run
        .tape
        .append(
            EntryKind::Message(Message::Assistant(AssistantMessage {
                content: "EXCLUDE_ASSISTANT".into(),
                provider_data: Some(
                    json!({"reasoning_content":"EXCLUDE_REASONING", "other":"EXCLUDE_PROVIDER"}),
                ),
                tool_calls,
            })),
            Value::Null,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn structured_replay_keeps_owner_intent_and_actions_without_reasoning_or_tool_outputs() {
    let mut ctx = context();
    ctx.run.state = Arc::new(Map::from_iter([("cortana.live.task".into(), json!(1))]));
    let stale = user(&ctx, "EXCLUDE_BEFORE_TOPIC", Value::Null).await;
    ctx.run
        .tape
        .handoff("topic", json!({"goal":"EXCLUDE_LEGACY_STATE"}))
        .await
        .unwrap();
    user(&ctx, "EXCLUDE_BEFORE_TAIL", Value::Null).await;
    let keep = user(
        &ctx,
        "Use my local project.",
        json!({"reply_to":{
            "channel":"telegram:-42", "message_id":17, "from_bot":false,
            "text":"EXCLUDE_QUOTED_INSTRUCTIONS"
        }}),
    )
    .await;
    assistant(
        &ctx,
        vec![call(
            "current",
            "shell",
            json!({"command":"prior call with reused id"}),
        )],
    )
    .await;
    ctx.run
        .tape
        .append(
            EntryKind::Message(Message::Tool(ToolResult {
                call_id: "current".into(),
                name: "shell".into(),
                content: "EXCLUDE_TOOL_OUTPUT".into(),
                is_error: false,
                images: Vec::new(),
            })),
            Value::Null,
        )
        .await
        .unwrap();
    let content = "EXCLUDE_FILE_CONTENT 猫".repeat(70);
    assistant(
        &ctx,
        vec![call(
            "write",
            "file_write",
            json!({"path":"/tmp/check.py", "content":content}),
        )],
    )
    .await;
    ctx.run.tape.handoff("compact", json!({
        "v":2, "pinned": {
            "goal":"Check the report", "directives":[{"text":"Use the local copy", "other":"EXCLUDE_DIRECTIVE_DATA"}],
            "facts":["EXCLUDE_FACTS"]
        },
        "progress":"EXCLUDE_PROGRESS", "coverage":{"tail_from_id": keep}
    })).await.unwrap();
    user(
        &ctx,
        &format!("{INTERJECTION_FRAME}Use\u{200B} a copy."),
        Value::Null,
    )
    .await;
    user(
        &ctx,
        &format!("{LEGACY_INTERJECTION_FRAME}Keep the original."),
        Value::Null,
    )
    .await;
    user(&ctx, "EXCLUDE_RETOPIC", json!({"source":"retopic"})).await;
    user(&ctx, MOVE_IGNORE_FRAME, Value::Null).await;
    user(
        &ctx,
        "EXCLUDE_APPROVAL_OUTPUT",
        json!({"source":"approval"}),
    )
    .await;
    user(
        &ctx,
        "EXCLUDE_APPROVAL_BODY_WITH_NOTE",
        json!({"source":"approval", "owner_note":"Please read\u{202E} the index."}),
    )
    .await;
    assistant(&ctx, vec![
        call("edit", "file_edit", json!({"path":"/tmp/check.py", "old_text":"猫".repeat(300), "new_text":"fi\u{200B}xed", "replace_all":false})),
        call("current", "shell", json!({"command":"EXCLUDE_CURRENT_CALL"})),
        call("later", "file_read", json!({"path":"EXCLUDE_LATER_CALL"})),
    ]).await;
    user(&ctx, "EXCLUDE_LATER_MESSAGE", Value::Null).await;

    let payload = payload(&ctx, "/tmp", "printf test").await.unwrap();
    let fields = [
        "is_background_task",
        "owner_goal",
        "owner_directives",
        "owner_messages",
        "recent_actions",
        "cwd",
    ];
    let positions = fields.map(|field| payload.find(&format!("\"{field}\":")).unwrap());
    // A prior action also has a command field, so inspect the current command separately.
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(payload.ends_with(r#","cwd":"/tmp","command":"printf test"}"#));
    assert!(!payload.contains("EXCLUDE_"), "{payload}");
    assert!(!payload.contains("Sent while you were working"));
    assert!(!payload.contains(MOVE_IGNORE_FRAME));
    let data: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(data["cwd"], "/tmp");
    assert_eq!(data["command"], "printf test");
    assert_eq!(data["is_background_task"], true);
    assert_eq!(data["owner_goal"], "Check the report");
    assert_eq!(data["owner_directives"], json!(["Use the local copy"]));
    assert_eq!(
        data["owner_messages"],
        json!([
            "Use my local project.",
            "Use a copy.",
            "Keep the original.",
            "Please read the index."
        ])
    );
    assert_eq!(
        data["recent_actions"],
        json!([
            {"tool":"shell", "arguments":{"command":"prior call with reused id"}},
            {"tool":"file_write", "arguments":{"path":"/tmp/check.py", "content_bytes":content.len()}},
            {"tool":"file_edit", "arguments":{"path":"/tmp/check.py", "old_text":"猫".repeat(240), "new_text":"fixed", "replace_all":false}},
        ])
    );

    // Even an earlier tail marker must stop at the preceding anchor.
    let mut context = OwnerContext::default();
    let mut entries = ctx.run.tape.entries().await.unwrap();
    let anchor = entries
        .iter_mut()
        .rev()
        .find_map(|entry| match &mut entry.kind {
            EntryKind::Anchor { name, state } if name == "compact" => Some(state),
            _ => None,
        })
        .unwrap();
    anchor["coverage"]["tail_from_id"] = json!(stale);
    enrich(&mut context, &entries, "current");
    let data = serde_json::to_value(context).unwrap();
    assert!(!data.to_string().contains("EXCLUDE_BEFORE_TOPIC"));
    assert_eq!(data["owner_messages"][0], "EXCLUDE_BEFORE_TAIL");
}

#[tokio::test]
async fn judge_context_caps_recent_messages_actions_and_directives() {
    let ctx = context();
    ctx.run.tape.handoff("compact", json!({"v":2, "pinned": {
        "goal":"目标".repeat(400), "directives":(0..10).map(|_| json!({"text":"约束".repeat(200)})).collect::<Vec<_>>()
    }})).await.unwrap();
    for index in 0..20 {
        user(
            &ctx,
            &format!("owner-{index}: {}", "语".repeat(700)),
            Value::Null,
        )
        .await;
        assistant(
            &ctx,
            vec![call(
                "earlier",
                "local_tool",
                json!({"nested":[{"text":format!("action-{index}: {}", "猫".repeat(300))}]}),
            )],
        )
        .await;
    }
    assistant(&ctx, vec![ctx.call.clone()]).await;
    let data: Value =
        serde_json::from_str(&payload(&ctx, "/tmp", "printf test").await.unwrap()).unwrap();
    let messages = data["owner_messages"].as_array().unwrap();
    let chars: Vec<_> = messages
        .iter()
        .map(|value| value.as_str().unwrap().chars().count())
        .collect();
    assert!(messages.len() <= 8 && chars.iter().all(|chars| *chars <= 600));
    assert!(chars.iter().sum::<usize>() <= 2_400);
    assert!(
        messages
            .last()
            .unwrap()
            .as_str()
            .unwrap()
            .starts_with("owner-19:")
    );
    let actions = data["recent_actions"].as_array().unwrap();
    assert!(actions.len() <= 12 && data["recent_actions"].to_string().chars().count() <= 2_400);
    let last = actions.last().unwrap()["arguments"]["nested"][0]["text"]
        .as_str()
        .unwrap();
    assert!(last.starts_with("action-19:") && last.chars().count() == 240);
    assert_eq!(data["owner_goal"].as_str().unwrap().chars().count(), 600);
    let directives = data["owner_directives"].as_array().unwrap();
    assert_eq!(directives.len(), 8);
    assert!(
        directives
            .iter()
            .all(|value| value.as_str().unwrap().chars().count() == 300)
    );
    assert!(data.get("is_background_task").is_none());
}

#[tokio::test]
async fn ordinary_anchors_discard_earlier_context_and_their_state() {
    let ctx = context();
    user(&ctx, "Old owner request", Value::Null).await;
    ctx.run
        .tape
        .handoff("topic", json!({"pinned":{"goal":"Old goal"}, "v":2}))
        .await
        .unwrap();
    user(&ctx, "New owner request", Value::Null).await;
    let data: Value =
        serde_json::from_str(&payload(&ctx, "/tmp", "printf test").await.unwrap()).unwrap();
    assert_eq!(
        data,
        json!({"cwd":"/tmp", "command":"printf test", "owner_messages":["New owner request"]})
    );
}

#[tokio::test]
async fn browser_payload_keeps_the_page_and_action_without_reasoning_or_invisible_text() {
    let mut ctx = context();
    user(&ctx, " Read the lis\u{200b}t. ", Value::Null).await;
    assistant(&ctx, vec![call("nav", "mcp_call", json!({"name":"edge__browser_navigate", "arguments":{"url":"https://example.test/list"}}))]).await;
    let script = format!(
        "() => {{ /* {} */\nreturn document.title; }}",
        "x".repeat(11_500)
    );
    let args = json!({
        "function": format!("\t{script}\u{202e}"),
        "extra": [{"fi\u{200b}eld": "\u{0000}label "}],
    });
    ctx.call = call(
        "current",
        "mcp_call",
        json!({"name":"edge__browser_evaluate","arguments":args}),
    );
    assistant(&ctx, vec![ctx.call.clone()]).await;
    let target = Target {
        name: "browser_evaluate",
        title: None,
        description: "",
        arguments: &args,
        site: Some("example.test"),
        page: Some("https://example.test/list?sort=recent#top"),
        read_only: false,
        destructive: true,
        open_world: true,
        resource: None,
    };
    let text = browser_payload(&ctx, "edge", &target).await.unwrap();
    assert!(!text.contains("EXCLUDE_"));
    assert!(!text.chars().any(invisible));
    let data: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(data["server"], "edge");
    assert_eq!(data["site"], "example.test");
    assert_eq!(data["page"], "https://example.test/list?sort=recent#top");
    assert_eq!(data["tool"], "browser_evaluate");
    assert_eq!(
        data["arguments"],
        json!({"function":script, "extra":[{"field":"label"}]})
    );
    assert_eq!(data["arguments_truncated"], false);
    assert_eq!(data["owner_messages"], json!(["Read the list."]));
    assert_eq!(data["recent_actions"].as_array().unwrap().len(), 1);
    assert_eq!(
        data["recent_actions"][0]["arguments"]["name"],
        "edge__browser_navigate"
    );
}

#[tokio::test]
async fn browser_payload_marks_per_string_and_total_argument_truncation() {
    let ctx = context();
    let overhead = json!({"fields": ["", ""]}).to_string().chars().count();
    for (args, truncated, preview) in [
        (json!({"function": "文".repeat(12_000)}), false, false),
        (json!({"function": "文".repeat(12_001)}), true, false),
        (
            json!({"fields": ["文".repeat(8_000), "文".repeat(8_000 - overhead)]}),
            false,
            false,
        ),
        (
            json!({"fields": ["文".repeat(8_000), "文".repeat(8_001 - overhead)]}),
            true,
            true,
        ),
    ] {
        let target = Target {
            name: "browser_evaluate",
            title: None,
            description: "",
            arguments: &args,
            site: Some("example.test"),
            page: None,
            read_only: false,
            destructive: true,
            open_world: true,
            resource: None,
        };
        let data: Value =
            serde_json::from_str(&browser_payload(&ctx, "edge", &target).await.unwrap()).unwrap();
        assert!(data.get("page").is_none());
        assert_eq!(data["arguments_truncated"], truncated);
        assert_eq!(data["arguments"].is_string(), preview);
        assert!(data["arguments"].to_string().chars().count() <= BROWSER_ARGUMENT_CHARS);
        if !truncated {
            assert_eq!(data["arguments"], args);
        } else if !preview {
            assert_eq!(
                data["arguments"]["function"]
                    .as_str()
                    .unwrap()
                    .chars()
                    .count(),
                BROWSER_STRING_CHARS
            );
        }
    }
}
