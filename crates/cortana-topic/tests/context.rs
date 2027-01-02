use cortana_core::{
    AssistantMessage, Context, EntryKind, Image, LastAnchor, Message, TapeEntry, ToolCall,
    ToolResult,
};
use cortana_topic::{CompactContext, ContextWindow, context_window};
use serde_json::{Value, json};

fn assistant(call_ids: &[&str]) -> EntryKind {
    EntryKind::Message(Message::Assistant(AssistantMessage {
        tool_calls: call_ids
            .iter()
            .map(|id| ToolCall {
                id: (*id).into(),
                name: "read".into(),
                arguments: json!({}),
            })
            .collect(),
        ..Default::default()
    }))
}

fn result(id: &str, content: &str) -> EntryKind {
    EntryKind::Message(Message::Tool(ToolResult {
        call_id: id.into(),
        name: "read".into(),
        content: content.into(),
        is_error: false,
        images: vec![Image {
            mime_type: "image/png".into(),
            data: "image".into(),
        }],
    }))
}

fn prune(through_entry_id: u64) -> EntryKind {
    EntryKind::Event {
        name: "compact_prune".into(),
        data: json!({"through_entry_id": through_entry_id}),
    }
}

fn entry(id: u64, kind: EntryKind) -> TapeEntry {
    TapeEntry {
        id,
        at: 0,
        kind,
        meta: Value::Null,
    }
}

fn v2(tape: &str, tail: u64) -> EntryKind {
    EntryKind::Anchor {
        name: "compact".into(),
        state: json!({
            "v": 2,
            "pinned": {"goal":"Goal", "goal_source":null, "directives":[], "facts":[], "next_directive_id":1, "next_fact_id":1},
            "progress": {"completed":[], "ruled_out":[], "open_questions":[], "next_step":"Continue"},
            "coverage": {
                "generation":2, "tape":tape, "covered_from_id":1, "covered_through_id":2,
                "tail_from_id":tail, "omitted_entries":2, "omitted_images":0, "in_run_resume":true
            }
        }),
    }
}

#[test]
fn v2_tail_resolves_the_first_existing_id_without_crossing_an_earlier_anchor() {
    let entries = [
        entry(1, EntryKind::Message(Message::User("Older topic".into()))),
        entry(
            4,
            EntryKind::Anchor {
                name: "topic".into(),
                state: Value::Null,
            },
        ),
        entry(7, EntryKind::Message(Message::User("Tail owner".into()))),
        entry(9, assistant(&["a"])),
        entry(12, result("a", "result stays verbatim")),
        entry(13, v2("topic", 2)),
        entry(17, EntryKind::Message(Message::User("Post-anchor".into()))),
    ];
    assert_eq!(
        context_window(&entries),
        ContextWindow {
            anchor_index: Some(5),
            replay_start: 2,
            has_handoff_message: true
        }
    );
    let expected: Vec<_> = entries[2..]
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message(message) => Some(message.clone()),
            _ => None,
        })
        .collect();
    let messages = CompactContext.messages(&entries);
    assert_eq!(messages[1..], expected);

    let mut absent = entries.clone();
    absent[5].kind = v2("topic", 99);
    assert_eq!(context_window(&absent).replay_start, 5);
    absent[5].kind = EntryKind::Anchor {
        name: "compact".into(),
        state: json!({"v":2,"coverage":{"tail_from_id":7}}),
    };
    assert_eq!(context_window(&absent).replay_start, 5);
    assert!(
        matches!(&CompactContext.messages(&absent)[0], Message::User(text) if text.starts_with("[handoff: compact]\n"))
    );
}

#[test]
fn dreaming_handoff_and_prune_previews_keep_the_original_references() {
    let output = format!("start {} finish", "🦀".repeat(400));
    let EntryKind::Message(Message::Tool(mut failed)) = result("b", &output) else {
        unreachable!()
    };
    failed.is_error = true;
    let entries = [
        entry(1, EntryKind::Message(Message::User("Original".into()))),
        entry(3, assistant(&["a", "b"])),
        entry(4, result("a", &output)),
        entry(5, EntryKind::Message(Message::Tool(failed))),
        entry(6, v2("cortana:dream", 3)),
        entry(
            7,
            EntryKind::Event {
                name: "compact_prune".into(),
                data: json!({"tape":"cortana:dream", "through_entry_id":5}),
            },
        ),
    ];
    let messages = CompactContext.messages(&entries);
    let [
        Message::User(handoff),
        Message::Assistant(_),
        Message::Tool(ok),
        Message::Tool(error),
    ] = &messages[..]
    else {
        panic!("unexpected replay");
    };
    assert!(handoff.contains("cortana:dream#1–2"));
    assert!(handoff.contains(r#"transcript_read(tape="cortana:dream", from=1, limit=20)"#));
    assert!(handoff.contains(r#"transcript_search(tape="cortana:dream")"#));
    assert!(ok.content.starts_with("start 🦀"));
    assert!(ok.content.ends_with("🦀 finish"));
    assert!(ok.content.len() < 512);
    assert!(ok.content.contains("ref cortana:dream#4]"));
    assert!(error.content.ends_with("ref cortana:dream#5]"));
    assert!(
        error
            .content
            .starts_with(&format!("{}\n", &output[..output.floor_char_boundary(512)]))
    );
    assert!(!ok.content.contains("transcript_read"));
    assert!(!error.content.contains("transcript_read"));
}

#[test]
fn pruned_history_does_not_repeat_pagination_instructions() {
    let output = format!(
        "archive#8 fact\n[truncated: call transcript_read(...) to continue]\narchive#9 {}\n[truncated: call transcript_read(...) to continue]",
        "x".repeat(1_500)
    );
    let mut page = result("a", &output);
    let EntryKind::Message(Message::Tool(tool)) = &mut page else {
        unreachable!()
    };
    tool.name = "transcript_read".into();
    let entries = [
        entry(1, assistant(&["a"])),
        entry(2, page),
        entry(3, prune(2)),
    ];
    let messages = CompactContext.messages(&entries);
    let Message::Tool(preview) = &messages[1] else {
        panic!("missing transcript excerpt");
    };
    assert!(preview.content.starts_with("archive#8 "));
    assert!(preview.content.ends_with("ref #2]"));
    assert!(!preview.content.contains("transcript_read"));
    assert!(
        matches!(&LastAnchor.messages(&entries)[1], Message::Tool(page) if page.content == output)
    );
}

#[test]
fn replay_skips_pruning_that_would_increase_bytes_or_estimated_tokens() {
    for tape in ["a".repeat(1_200), "标".repeat(180)] {
        let entries = [
            entry(1, assistant(&["a"])),
            entry(2, result("a", &"a".repeat(1_024))),
            entry(
                3,
                EntryKind::Event {
                    name: "compact_prune".into(),
                    data: json!({"through_entry_id":2, "tape":tape}),
                },
            ),
        ];
        assert_eq!(
            CompactContext.messages(&entries),
            LastAnchor.messages(&entries)
        );
    }
}

#[test]
fn replay_keeps_last_anchor_tool_order_and_interrupted_call_repair() {
    assert_eq!(
        context_window(&[]),
        ContextWindow {
            anchor_index: None,
            replay_start: 0,
            has_handoff_message: false
        }
    );
    let output = "x".repeat(1_024);
    let mut entries = vec![
        entry(1, assistant(&["old"])),
        entry(2, result("old", &output)),
        entry(3, prune(20)),
        entry(
            4,
            EntryKind::Anchor {
                name: "compact".into(),
                state: json!({"goal": "original"}),
            },
        ),
        entry(5, assistant(&["a", "b", "missing"])),
        entry(6, result("b", &output)),
        entry(
            7,
            EntryKind::Event {
                name: "audit".into(),
                data: Value::Null,
            },
        ),
        entry(8, result("a", "small")),
        entry(9, result("b", "duplicate")),
        entry(10, EntryKind::Message(Message::User("Continue".into()))),
        entry(11, result("orphan", "unpaired")),
        entry(12, assistant(&["b"])),
        entry(13, result("b", &output)),
    ];
    assert_eq!(
        context_window(&entries),
        ContextWindow {
            anchor_index: Some(3),
            replay_start: 3,
            has_handoff_message: true
        }
    );
    let mut expected = LastAnchor.messages(&entries);
    assert_eq!(CompactContext.messages(&entries), expected);

    entries.push(entry(14, prune(13)));
    entries.push(entry(15, prune(8)));
    let Message::Tool(tool) = &mut expected[3] else {
        panic!("missing result for b in call order");
    };
    assert_eq!(tool.call_id, "b");
    let edge = "x".repeat(192);
    tool.content =
        format!("{edge}\n[tool output truncated: read, 1024 bytes, status=ok; ref #6]\n{edge}");
    assert_eq!(CompactContext.messages(&entries), expected);
    assert!(
        matches!(&expected[4], Message::Tool(tool) if tool.call_id == "missing" && tool.is_error)
    );

    entries.push(entry(
        16,
        EntryKind::Anchor {
            name: "new".into(),
            state: Value::Null,
        },
    ));
    assert_eq!(
        context_window(&entries),
        ContextWindow {
            anchor_index: Some(15),
            replay_start: 15,
            has_handoff_message: false
        }
    );
    assert!(CompactContext.messages(&entries).is_empty());
}
