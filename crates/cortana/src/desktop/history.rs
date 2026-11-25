use std::collections::{HashMap, VecDeque};

use cortana_core::{EntryKind, Message, TapeEntry};
use serde::Serialize;
use serde_json::{Value, json};

use crate::app::INTERJECTION_FRAME;

pub(super) const REPLY_EVENT: &str = "desktop_reply";

#[derive(Serialize)]
struct Tool<'a> {
    name: &'a str,
    is_error: bool,
}

pub(super) fn history(entries: &[TapeEntry], before: Option<u64>, limit: usize) -> Value {
    let mut items = VecDeque::new();
    let mut tools = Vec::new();
    let mut run = None;
    let first_hidden =
        entries.partition_point(|entry| before.is_none_or(|before| entry.id < before));
    for (index, entry) in entries[..first_hidden].iter().enumerate() {
        if let Some(id) = entry.meta["run_id"].as_str()
            && run != Some(id)
        {
            run = Some(id);
            tools.clear();
        }
        let item = match &entry.kind {
            EntryKind::Message(Message::User(text)) => {
                let text = if let Some(text) = text.strip_prefix(INTERJECTION_FRAME) {
                    text
                } else {
                    tools.clear();
                    text
                };
                Some(item(entry, "owner", text))
            }
            EntryKind::Message(Message::Assistant(message)) => {
                let task = entry.meta["source"] == "task"
                    || (entry.meta.is_null() && is_task_reply(&message.content));
                let visible = (!message.content.trim().is_empty()).then(|| {
                    if task {
                        let mut visible = item(entry, "cortana", &message.content);
                        visible["source"] = json!("task");
                        visible
                    } else {
                        assistant(entry, &message.content, &tools)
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
                let mut visible = assistant(entry, text, &tools);
                visible["source"] = json!("reply");
                visible
            }),
            EntryKind::Event { name, .. } if name == "run" => {
                tools.clear();
                run = None;
                None
            }
            EntryKind::Anchor { .. } => {
                tools.clear();
                run = None;
                None
            }
            _ => None,
        };
        if let Some(item) = item {
            if items.len() > limit {
                items.pop_front();
            }
            items.push_back(item);
        }
    }
    let more = items.len() > limit;
    if more {
        items.pop_front();
    }
    json!({"items": items, "more": more})
}

fn item(entry: &TapeEntry, role: &str, text: &str) -> Value {
    json!({"id": entry.id, "at": entry.at, "role": role, "text": text})
}

fn assistant(entry: &TapeEntry, text: &str, tools: &[Tool<'_>]) -> Value {
    let mut item = item(entry, "cortana", text);
    if !tools.is_empty() {
        item["tools"] = json!(tools);
    }
    item
}

fn batch_results(entries: &[TapeEntry]) -> HashMap<&str, bool> {
    let mut results = HashMap::new();
    for entry in entries {
        match &entry.kind {
            EntryKind::Message(Message::Tool(result)) => {
                results.insert(result.call_id.as_str(), result.is_error);
            }
            EntryKind::Event { .. } => (),
            _ => break,
        }
    }
    results
}

fn is_task_reply(text: &str) -> bool {
    text.strip_prefix("[Task #")
        .and_then(|text| text.split_once("] "))
        .is_some_and(|(id, _)| id.parse::<u64>().is_ok())
}
