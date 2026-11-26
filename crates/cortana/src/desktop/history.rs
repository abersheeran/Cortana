use std::collections::{HashMap, VecDeque};

use cortana_core::{EntryKind, Message};
use cortana_store_sqlite::SequencedEntry;
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    app::INTERJECTION_FRAME,
    hub::{MOVE_IGNORE_FRAME, task_reply_id},
};

pub(crate) const REPLY_EVENT: &str = "desktop_reply";

#[derive(Serialize)]
struct Tool<'a> {
    name: &'a str,
    is_error: bool,
}

pub(super) fn history(
    topics: &[(u64, String)],
    entries: &[SequencedEntry],
    before: Option<u64>,
    limit: usize,
) -> Value {
    let mut tapes: HashMap<_, Vec<_>> = HashMap::new();
    for entry in entries {
        tapes.entry(entry.tape.as_str()).or_default().push(entry);
    }
    let mut items = Vec::new();
    for (topic, tape) in topics {
        if let Some(entries) = tapes.remove(tape.as_str()) {
            items.extend(tape_history(*topic, &entries, before, limit));
        }
    }
    items.sort_unstable_by_key(|(seq, _)| *seq);
    let more = items.len() > limit;
    let skip = items.len().saturating_sub(limit);
    let items: Vec<_> = items.into_iter().skip(skip).map(|(_, item)| item).collect();
    json!({"items": items, "more": more})
}

fn tape_history(
    topic: u64,
    entries: &[&SequencedEntry],
    before: Option<u64>,
    limit: usize,
) -> VecDeque<(u64, Value)> {
    let mut items = VecDeque::new();
    let mut tools = Vec::new();
    let mut run = None;
    let first_hidden =
        entries.partition_point(|entry| before.is_none_or(|before| entry.seq < before));
    for (index, row) in entries[..first_hidden].iter().enumerate() {
        let entry = &row.entry;
        let entry_run = entry.meta["run_id"].as_str();
        let same_run = entry_run.is_some() && entry_run == run;
        if let Some(id) = entry_run
            && !same_run
        {
            run = Some(id);
            tools.clear();
        }
        let item = |role, text: &str| json!({"id": row.seq, "at": entry.at, "role": role, "text": text, "topic": topic});
        let assistant = |text: &str, tools: &[Tool<'_>]| {
            let mut item = item("cortana", text);
            if !tools.is_empty() {
                item["tools"] = json!(tools);
            }
            item
        };
        let visible = match &entry.kind {
            EntryKind::Message(Message::User(text)) if text == MOVE_IGNORE_FRAME => None,
            EntryKind::Message(Message::User(text)) => {
                let text = if let Some(text) = text.strip_prefix(INTERJECTION_FRAME) {
                    text
                } else {
                    tools.clear();
                    text
                };
                Some(item("owner", text))
            }
            EntryKind::Message(Message::Assistant(message)) => {
                let task = entry.meta["source"] == "task"
                    || (entry.meta.is_null() && task_reply_id(&message.content).is_some());
                let visible = (!message.content.trim().is_empty()).then(|| {
                    if task {
                        let mut visible = item("cortana", &message.content);
                        visible["source"] = json!("task");
                        visible
                    } else {
                        assistant(&message.content, &tools)
                    }
                });
                if !message.tool_calls.is_empty() {
                    let results = batch_results(&entries[index + 1..]);
                    tools.extend(message.tool_calls.iter().map(|call| Tool {
                        name: &call.name,
                        is_error: results.get(call.id.as_str()).copied().unwrap_or(true),
                    }));
                }
                if message.tool_calls.is_empty() && !task {
                    tools.clear();
                }
                visible
            }
            EntryKind::Event { name, data } if name == REPLY_EVENT => data.as_str().map(|text| {
                let mut visible = assistant(text, &tools);
                visible["source"] = json!("reply");
                visible
            }),
            EntryKind::Event { name, .. } if name == "run" => {
                tools.clear();
                run = None;
                None
            }
            EntryKind::Anchor { .. } if !same_run => {
                tools.clear();
                run = None;
                None
            }
            _ => None,
        };
        if let Some(item) = visible {
            if items.len() > limit {
                items.pop_front();
            }
            items.push_back((row.seq, item));
        }
    }
    items
}

fn batch_results<'a>(entries: &[&'a SequencedEntry]) -> HashMap<&'a str, bool> {
    let mut results = HashMap::new();
    for entry in entries {
        match &entry.entry.kind {
            EntryKind::Message(Message::Tool(result)) => {
                results.insert(result.call_id.as_str(), result.is_error);
            }
            EntryKind::Event { .. } => (),
            _ => break,
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use cortana_core::{AssistantMessage, TapeEntry, ToolCall, ToolResult};

    use super::*;

    #[test]
    fn history_preserves_tools_only_across_anchors_from_the_current_run() {
        for (anchor_meta, expected) in [
            (
                json!({"run_id": "active"}),
                json!([{"name": "work", "is_error": false}]),
            ),
            (json!({"run_id": "other"}), Value::Null),
            (Value::Null, Value::Null),
        ] {
            let active = json!({"run_id":"active"});
            let entries: Vec<_> = [
                (
                    EntryKind::Message(Message::User("Do the work".into())),
                    active.clone(),
                ),
                (
                    EntryKind::Message(Message::Assistant(AssistantMessage {
                        tool_calls: vec![ToolCall {
                            id: "call".into(),
                            name: "work".into(),
                            arguments: json!({}),
                        }],
                        ..Default::default()
                    })),
                    active.clone(),
                ),
                (
                    EntryKind::Message(Message::Tool(ToolResult {
                        call_id: "call".into(),
                        name: "work".into(),
                        content: "Completed".into(),
                        is_error: false,
                        images: Vec::new(),
                    })),
                    active.clone(),
                ),
                (
                    EntryKind::Anchor {
                        name: "compact".into(),
                        state: json!("Work recorded"),
                    },
                    anchor_meta,
                ),
                (
                    EntryKind::Message(Message::Assistant(AssistantMessage {
                        content: "The work is done".into(),
                        ..Default::default()
                    })),
                    active,
                ),
            ]
            .into_iter()
            .enumerate()
            .map(|(index, (kind, meta))| {
                let id = index as u64 + 1;
                SequencedEntry {
                    seq: id,
                    tape: "desktop".into(),
                    entry: TapeEntry {
                        id,
                        at: 0,
                        kind,
                        meta,
                    },
                }
            })
            .collect();
            let page = history(&[(1, "desktop".into())], &entries, None, 10);
            assert_eq!(page["items"][1]["text"], "The work is done");
            assert_eq!(page["items"][1]["tools"], expected);
        }
    }
}
