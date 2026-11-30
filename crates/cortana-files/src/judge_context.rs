use std::collections::VecDeque;

use cortana_core::{BoxError, EntryKind, Message, TapeEntry, ToolCall, ToolContext};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::{FileAction, auto::hides_text};

// These frames are written by the app. Keep the extraction in step with the shell judge.
const MOVE_IGNORE_FRAME: &str = "[主人把上一条移到了别的话题，请忽略]";
const INTERJECTION_FRAME: &str = "[Sent while you were working on this topic. Answer with reply now if it should reach the owner before your final reply. Adjust or stop your current work if this changes it; otherwise carry on.]\n";
const LEGACY_INTERJECTION_FRAME: &str = "[Sent while you were working. Answer with reply now if it should reach the owner before your final reply. Start independent new work as a background task. Carry on unless this changes or stops your work.]\n";
const ARG_CHARS: usize = 240;
const GROUP_CHARS: usize = 2_400;

#[derive(Default, Serialize)]
struct OwnerContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    is_background_task: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_goal: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    owner_directives: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    owner_messages: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recent_actions: Vec<Value>,
}

#[derive(Serialize)]
struct Payload<'a> {
    #[serde(flatten)]
    context: OwnerContext,
    action: &'static str,
    path: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved_path: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    overwrites_existing: Option<bool>,
    bytes: usize,
    lines: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    replace_all: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    old_preview: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    new_preview: Option<String>,
}

pub(super) async fn payload(
    ctx: &ToolContext,
    path: &str,
    resolved: &str,
    action: FileAction<'_>,
) -> Result<String, BoxError> {
    let entries = ctx.run.tape.entries().await?;
    let mut context = OwnerContext {
        is_background_task: ctx
            .run
            .state
            .contains_key("cortana.live.task")
            .then_some(true),
        ..Default::default()
    };
    enrich(&mut context, &entries, &ctx.call.id);
    let (action, text, overwrites_existing, replace_all, content_preview, old_preview, new_preview) =
        match action {
            FileAction::Write { content } => (
                "file_write",
                content,
                Some(tokio::fs::symlink_metadata(resolved).await.is_ok()),
                None,
                Some(preview(content, 2_000)),
                None,
                None,
            ),
            FileAction::Edit {
                old_text,
                new_text,
                replace_all,
            } => (
                "file_edit",
                new_text,
                None,
                Some(replace_all),
                None,
                Some(preview(old_text, 1_000)),
                Some(preview(new_text, 1_000)),
            ),
            FileAction::Read { .. } => unreachable!("reads do not consult the file judge"),
        };
    Ok(serde_json::to_string(&Payload {
        context,
        action,
        path,
        resolved_path: (path != resolved).then_some(resolved),
        overwrites_existing,
        bytes: text.len(),
        lines: text.lines().count(),
        replace_all,
        content_preview,
        old_preview,
        new_preview,
    })?)
}

fn preview(text: &str, limit: usize) -> String {
    let mut chars = text.char_indices();
    if chars.nth(limit).is_none() {
        return text.to_owned();
    }
    let (head, _) = text
        .char_indices()
        .nth(limit / 2)
        .expect("text exceeds limit");
    let (tail, _) = text
        .char_indices()
        .rev()
        .nth(limit / 2 - 2)
        .expect("text exceeds limit");
    format!("{}…{}", &text[..head], &text[tail..])
}

fn enrich(context: &mut OwnerContext, entries: &[TapeEntry], current_call_id: &str) {
    let replay = replay_window(context, entries);
    // Providers can reuse call IDs in later steps. The current call is in the latest batch.
    let current_batch = replay.iter().rposition(|entry| {
        matches!(&entry.kind, EntryKind::Message(Message::Assistant(message))
            if message.tool_calls.iter().any(|call| call.id == current_call_id))
    });
    let mut owner_messages = VecDeque::new();
    let mut recent_actions = VecDeque::new();
    'entries: for (index, entry) in replay.iter().enumerate() {
        match &entry.kind {
            EntryKind::Message(Message::User(text)) => {
                let text = match entry.meta["source"].as_str() {
                    _ if text == MOVE_IGNORE_FRAME => continue,
                    Some("retopic") => continue,
                    Some("approval") => entry.meta["owner_note"].as_str().unwrap_or_default(),
                    _ => text
                        .strip_prefix(INTERJECTION_FRAME)
                        .or_else(|| text.strip_prefix(LEGACY_INTERJECTION_FRAME))
                        .unwrap_or(text),
                };
                let text = visible_excerpt(text, 600);
                if !text.is_empty() {
                    let chars = text.chars().count();
                    push_recent(&mut owner_messages, text, chars, 8);
                }
            }
            EntryKind::Message(Message::Assistant(message)) => {
                for call in &message.tool_calls {
                    if current_batch == Some(index) && call.id == current_call_id {
                        break 'entries;
                    }
                    let mut arguments = compact_arguments(call);
                    let tool = visible_excerpt(&call.name, ARG_CHARS);
                    let mut summary = json!({"tool": tool, "arguments": arguments});
                    let mut chars = summary.to_string().chars().count();
                    if chars + 2 > GROUP_CHARS {
                        arguments = summary["arguments"].take();
                        let preview = visible_excerpt(&arguments.to_string(), ARG_CHARS);
                        summary["arguments"] = json!({"preview": preview, "truncated": true});
                        chars = summary.to_string().chars().count();
                    }
                    // Each action consumes a separator in the serialized array.
                    push_recent(&mut recent_actions, summary, chars + 1, 12);
                }
            }
            _ => (),
        }
    }
    context.owner_messages = owner_messages.into_iter().map(|(text, _)| text).collect();
    context.recent_actions = recent_actions
        .into_iter()
        .map(|(action, _)| action)
        .collect();
}

fn replay_window<'a>(context: &mut OwnerContext, entries: &'a [TapeEntry]) -> &'a [TapeEntry] {
    let anchor = |entry: &TapeEntry| matches!(entry.kind, EntryKind::Anchor { .. });
    let Some(index) = entries.iter().rposition(anchor) else {
        return entries;
    };
    let EntryKind::Anchor { name, state } = &entries[index].kind else {
        unreachable!();
    };
    if name == "compact" && state["v"] == 2 {
        let pinned = &state["pinned"];
        if let Some(goal) = pinned["goal"].as_str() {
            let goal = visible_excerpt(goal, 600);
            if !goal.is_empty() {
                context.owner_goal = Some(goal);
            }
        }
        context.owner_directives = pinned["directives"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| entry["text"].as_str())
            .map(|text| visible_excerpt(text, 300))
            .filter(|text| !text.is_empty())
            .take(8)
            .collect();
        if let Some(id) = state["coverage"]["tail_from_id"].as_u64() {
            let start = entries[..index]
                .iter()
                .rposition(anchor)
                .map_or(0, |i| i + 1);
            let offset = entries[start..index].partition_point(|entry| entry.id < id);
            return &entries[start + offset..];
        }
    }
    &entries[index + 1..]
}

fn push_recent<T>(items: &mut VecDeque<(T, usize)>, item: T, chars: usize, max: usize) {
    if chars >= GROUP_CHARS {
        return;
    }
    let mut total = chars + items.iter().map(|(_, chars)| chars).sum::<usize>();
    while items.len() >= max || total >= GROUP_CHARS {
        if let Some((_, chars)) = items.pop_front() {
            total -= chars;
        }
    }
    items.push_back((item, chars));
}

fn compact_arguments(call: &ToolCall) -> Value {
    let args = &call.arguments;
    match call.name.as_str() {
        "file_write" => json!({
            "path": compact_value(&args["path"], &mut 1),
            "content_bytes": args["content"].as_str().map(str::len),
        }),
        "file_edit" => Value::Object(
            ["path", "old_text", "new_text", "replace_all"]
                .into_iter()
                .filter_map(|key| Some((key.into(), compact_value(args.get(key)?, &mut 1))))
                .collect(),
        ),
        _ => compact_value(args, &mut 64),
    }
}

fn compact_value(value: &Value, remaining: &mut usize) -> Value {
    *remaining -= 1;
    match value {
        Value::String(text) => json!(visible_excerpt(text, ARG_CHARS)),
        Value::Array(items) => {
            let mut compact = Vec::new();
            for item in items.iter().take(12) {
                if *remaining == 0 {
                    break;
                }
                compact.push(compact_value(item, remaining));
            }
            Value::Array(compact)
        }
        Value::Object(fields) => {
            let mut compact = Map::new();
            for (key, value) in fields.iter().take(12) {
                if *remaining == 0 {
                    break;
                }
                compact.insert(
                    visible_excerpt(key, ARG_CHARS),
                    compact_value(value, remaining),
                );
            }
            Value::Object(compact)
        }
        value => value.clone(),
    }
}

pub(super) fn visible_excerpt(text: &str, max: usize) -> String {
    text.chars()
        .filter(|&ch| !hides_text(ch))
        .skip_while(|ch| ch.is_whitespace())
        .take(max)
        .collect::<String>()
        .trim_end()
        .to_owned()
}
