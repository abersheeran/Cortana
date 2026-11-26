use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use cortana_core::{
    AssistantMessage, Context, EntryKind, Image, InMemoryTapeStore, JsonlTapeStore, LastAnchor,
    Message, Tape, TapeStore, ToolCall, ToolResult,
};
use futures::future::join_all;
use serde_json::{Value, json};

fn recorded_message(message: Message) -> EntryKind {
    EntryKind::Message(message)
}

fn tool_call(id: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "work".into(),
        arguments: json!({}),
    }
}

fn tool_result(id: &str) -> ToolResult {
    ToolResult {
        call_id: id.into(),
        name: "work".into(),
        content: "worked".into(),
        is_error: false,
        images: Vec::new(),
    }
}

fn interrupted(id: &str) -> Message {
    Message::Tool(ToolResult {
        content: "tool call interrupted: no result recorded".into(),
        is_error: true,
        ..tool_result(id)
    })
}

#[test]
fn tool_result_images_round_trip_and_legacy_results_stay_text_only() {
    let legacy = json!({"call_id":"one", "name":"work", "content":"worked", "is_error":false});
    let mut result: ToolResult = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(result, tool_result("one"));
    assert_eq!(serde_json::to_value(&result).unwrap(), legacy);

    result.images.push(Image {
        mime_type: "image/jpeg".into(),
        data: "YWJj".into(),
    });
    let encoded = serde_json::to_value(&result).unwrap();
    assert_eq!(
        encoded["images"],
        json!([{"mime_type":"image/jpeg","data":"YWJj"}])
    );
    assert_eq!(
        serde_json::from_value::<ToolResult>(encoded).unwrap(),
        result
    );
}

#[test]
fn messages_serialize_with_roles_and_preserve_opaque_data() {
    let messages = [
        ("system", Message::System("instructions".into())),
        ("user", Message::User("prompt".into())),
        (
            "assistant",
            Message::Assistant(AssistantMessage {
                content: String::new(),
                tool_calls: vec![tool_call("id")],
                provider_data: Some(json!({"signature": [1, "opaque"]})),
            }),
        ),
        (
            "assistant",
            Message::Assistant(AssistantMessage {
                provider_data: Some(Value::Null),
                ..Default::default()
            }),
        ),
        ("assistant", Message::Assistant(AssistantMessage::default())),
        ("tool", Message::Tool(tool_result("id"))),
    ];
    for (role, message) in messages {
        let form = serde_json::to_value(&message).unwrap();
        assert_eq!(form["role"], role);
        assert_eq!(serde_json::from_value::<Message>(form).unwrap(), message);
    }
}

#[tokio::test]
async fn last_anchor_carries_state_forward_and_events_stay_on_tape() {
    let tape = Tape::new("context", Arc::new(InMemoryTapeStore::default()));
    tape.append(
        recorded_message(Message::User("old prompt".into())),
        Value::Null,
    )
    .await
    .unwrap();
    tape.handoff("older", json!({"previous": true}))
        .await
        .unwrap();
    tape.append(
        recorded_message(Message::User("older phase".into())),
        Value::Null,
    )
    .await
    .unwrap();
    tape.handoff("current", json!({"carry": "this"}))
        .await
        .unwrap();
    tape.event("audit", json!({"hidden": true})).await.unwrap();
    tape.append(
        recorded_message(Message::Tool(tool_result("orphan"))),
        Value::Null,
    )
    .await
    .unwrap();
    tape.append(
        recorded_message(Message::User("new prompt".into())),
        Value::Null,
    )
    .await
    .unwrap();

    let entries = tape.entries().await.unwrap();
    assert_eq!(entries.len(), 7);
    assert_eq!(
        LastAnchor.messages(&entries),
        [
            Message::User("[handoff: current]\n{\"carry\":\"this\"}".into()),
            Message::User("new prompt".into()),
        ]
    );
    tape.handoff("empty", Value::Null).await.unwrap();
    assert!(
        LastAnchor
            .messages(&tape.entries().await.unwrap())
            .is_empty()
    );
}

#[tokio::test]
async fn repair_fills_gaps_in_call_order_and_drops_unmatched_results() {
    let tape = Tape::new("repair", Arc::new(InMemoryTapeStore::default()));
    let first = Message::Assistant(AssistantMessage {
        tool_calls: vec![
            tool_call("missing"),
            tool_call("second"),
            tool_call("third"),
        ],
        ..Default::default()
    });
    let last = Message::Assistant(AssistantMessage {
        tool_calls: vec![tool_call("at end")],
        ..Default::default()
    });
    let kinds = [
        recorded_message(Message::Tool(tool_result("too early"))),
        recorded_message(first.clone()),
        recorded_message(Message::Tool(tool_result("third"))),
        EntryKind::Event {
            name: "between results".into(),
            data: Value::Null,
        },
        recorded_message(Message::Tool(tool_result("unmatched"))),
        recorded_message(Message::Tool(tool_result("second"))),
        recorded_message(Message::Tool(tool_result("second"))),
        recorded_message(Message::User("next".into())),
        recorded_message(Message::Tool(tool_result("missing"))),
        recorded_message(last.clone()),
    ];
    for kind in kinds {
        tape.append(kind, Value::Null).await.unwrap();
    }

    assert_eq!(
        LastAnchor.messages(&tape.entries().await.unwrap()),
        [
            first,
            interrupted("missing"),
            Message::Tool(tool_result("second")),
            Message::Tool(tool_result("third")),
            Message::User("next".into()),
            last,
            interrupted("at end"),
        ]
    );
}

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "cortana-core-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn log_file(dir: &Path) -> PathBuf {
    dir.join("tape-6c6f67.jsonl")
}

#[tokio::test]
async fn jsonl_round_trips_records_and_continues_ids_in_a_new_instance() {
    let scratch = ScratchDir::new();
    let dir = scratch.path().join("nested/tapes");
    let tape = Tape::new("log", Arc::new(JsonlTapeStore::new(&dir).unwrap()));
    assert!(tape.entries().await.unwrap().is_empty());
    let user = tape
        .append(
            recorded_message(Message::User("line one\nline two".into())),
            Value::Null,
        )
        .await
        .unwrap();
    let assistant = tape
        .append(
            recorded_message(Message::Assistant(AssistantMessage {
                provider_data: Some(json!({"opaque": [1, null]})),
                ..Default::default()
            })),
            json!({"run_id": "1"}),
        )
        .await
        .unwrap();
    let anchor = tape
        .handoff("after", json!({"summary": "two lines"}))
        .await
        .unwrap();
    drop(tape);

    let recovered = Tape::new("log", Arc::new(JsonlTapeStore::new(&dir).unwrap()));
    assert_eq!(
        recovered.entries().await.unwrap(),
        [user.clone(), assistant.clone(), anchor.clone()]
    );
    let event = recovered
        .event("custom", json!({"final": true}))
        .await
        .unwrap();
    assert_eq!([user.id, assistant.id, anchor.id, event.id], [1, 2, 3, 4]);
    assert_eq!(
        recovered.entries().await.unwrap(),
        [user, assistant, anchor, event]
    );

    let contents = fs::read_to_string(log_file(&dir)).unwrap();
    let lines: Vec<Value> = contents
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0]["kind"], "message");
    assert_eq!(lines[0]["payload"]["role"], "user");
    assert!(lines[0].get("meta").is_none());
    assert_eq!(lines[1]["meta"], json!({"run_id": "1"}));
}

#[tokio::test]
async fn filename_encoding_keeps_names_distinct_and_inside_the_directory() {
    let scratch = ScratchDir::new();
    let dir = scratch.path().join("tapes");
    let store = JsonlTapeStore::new(&dir).unwrap();
    let names = [
        "../escape",
        "..%2Fescape",
        "/absolute",
        "a/b",
        "a%2Fb",
        "case",
        "CASE",
        "é",
        "e\u{301}",
    ];
    for name in names {
        let entry = store
            .append(
                name,
                recorded_message(Message::User(name.into())),
                Value::Null,
            )
            .await
            .unwrap();
        assert_eq!(entry.id, 1);
    }
    assert!(store.read("").await.is_err());
    assert!(
        store
            .append(
                "",
                recorded_message(Message::User("empty".into())),
                Value::Null
            )
            .await
            .is_err()
    );
    assert_eq!(fs::read_dir(scratch.path()).unwrap().count(), 1);
    let files: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|file| file.unwrap())
        .collect();
    assert_eq!(files.len(), names.len());
    for file in files {
        assert!(file.file_type().unwrap().is_file());
        let filename = file.file_name();
        let encoded = filename
            .to_str()
            .unwrap()
            .strip_prefix("tape-")
            .unwrap()
            .strip_suffix(".jsonl")
            .unwrap();
        assert!(
            encoded
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        );
    }
    for name in names {
        let entries = store.read(name).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].kind,
            recorded_message(Message::User(name.into()))
        );
    }
}

#[tokio::test]
async fn jsonl_appends_are_serialized_across_live_store_instances() {
    let scratch = ScratchDir::new();
    let first = JsonlTapeStore::new(scratch.path()).unwrap();
    let second = JsonlTapeStore::new(scratch.path()).unwrap();
    let mut written = vec![
        first
            .append(
                "log",
                recorded_message(Message::User("first".into())),
                Value::Null,
            )
            .await
            .unwrap(),
        second
            .append(
                "log",
                recorded_message(Message::User("second".into())),
                Value::Null,
            )
            .await
            .unwrap(),
    ];
    for result in join_all((0..16).map(|index| {
        let store = if index % 2 == 0 { &first } else { &second };
        store.append(
            "log",
            recorded_message(Message::User(index.to_string())),
            Value::Null,
        )
    }))
    .await
    {
        written.push(result.unwrap());
    }

    written.sort_by_key(|entry| entry.id);
    assert_eq!(
        written.iter().map(|entry| entry.id).collect::<Vec<_>>(),
        (1..=18).collect::<Vec<_>>()
    );
    assert_eq!(first.read("log").await.unwrap(), written);
    assert_eq!(second.read("log").await.unwrap(), written);
}

#[tokio::test]
async fn jsonl_ignores_and_recovers_an_invalid_last_line() {
    let scratch = ScratchDir::new();
    let store = JsonlTapeStore::new(scratch.path()).unwrap();
    let path = log_file(scratch.path());
    let first = store
        .append(
            "log",
            recorded_message(Message::User("first".into())),
            Value::Null,
        )
        .await
        .unwrap();
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"id\":\xff")
        .unwrap();

    let reopened = JsonlTapeStore::new(scratch.path()).unwrap();
    assert_eq!(
        reopened.read("log").await.unwrap(),
        std::slice::from_ref(&first)
    );
    let second = reopened
        .append(
            "log",
            recorded_message(Message::User("second".into())),
            Value::Null,
        )
        .await
        .unwrap();
    assert_eq!(second.id, 2);
    assert_eq!(
        store.read("log").await.unwrap(),
        [first.clone(), second.clone()]
    );

    let mut bytes = fs::read(&path).unwrap();
    assert_eq!(bytes.pop(), Some(b'\n'));
    fs::write(&path, bytes).unwrap();
    assert_eq!(
        store.read("log").await.unwrap(),
        [first.clone(), second.clone()]
    );
    let third = store
        .append(
            "log",
            recorded_message(Message::User("third".into())),
            Value::Null,
        )
        .await
        .unwrap();
    assert_eq!(third.id, 3);
    assert_eq!(reopened.read("log").await.unwrap(), [first, second, third]);
}

#[tokio::test]
async fn jsonl_rejects_an_invalid_middle_line_without_overwriting_it() {
    let scratch = ScratchDir::new();
    let store = JsonlTapeStore::new(scratch.path()).unwrap();
    let path = log_file(scratch.path());
    for text in ["one", "two"] {
        store
            .append(
                "log",
                recorded_message(Message::User(text.into())),
                Value::Null,
            )
            .await
            .unwrap();
    }
    let original = fs::read_to_string(&path).unwrap();
    let (first, second) = original.split_once('\n').unwrap();
    let corrupt = format!("{first}\ninvalid\n{second}");
    fs::write(&path, &corrupt).unwrap();

    let error = store.read("log").await.unwrap_err();
    assert!(error.to_string().contains("line 2"));
    let error = store
        .append(
            "log",
            recorded_message(Message::User("three".into())),
            Value::Null,
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("line 2"));
    assert_eq!(fs::read_to_string(&path).unwrap(), corrupt);
}
