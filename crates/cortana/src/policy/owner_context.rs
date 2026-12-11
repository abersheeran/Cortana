use std::collections::VecDeque;

use cortana_core::{BoxError, EntryKind, Message, TapeEntry, ToolCall, ToolContext};
use cortana_mcp::Target;
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::paths::invisible;

// Strip conversation-routing frames from actual owner messages.
const MOVE_IGNORE_FRAME: &str = "[主人把上一条移到了别的话题，请忽略]";
const INTERJECTION_FRAME: &str = "[Sent while you were working on this topic. Answer with reply now if it should reach the owner before your final reply. Adjust or stop your current work if this changes it; otherwise carry on.]\n";
const LEGACY_INTERJECTION_FRAME: &str = "[Sent while you were working. Answer with reply now if it should reach the owner before your final reply. Start independent new work as a background task. Carry on unless this changes or stops your work.]\n";
const ARG_CHARS: usize = 240;
const GROUP_CHARS: usize = 2_400;
const BROWSER_STRING_CHARS: usize = 12_000;
const BROWSER_ARGUMENT_CHARS: usize = 16_000;

/// Owner instructions and recent tool calls without assistant text or tool results.
#[derive(Default, Serialize)]
pub(super) struct OwnerContext {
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
    cwd: &'a str,
    command: &'a str,
}

#[derive(Serialize)]
struct BrowserPayload<'a> {
    #[serde(flatten)]
    context: OwnerContext,
    server: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    site: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    page: Option<&'a str>,
    tool: &'a str,
    arguments: Value,
    arguments_truncated: bool,
}

/// Collects the shared context sent to approval judges.
pub(super) async fn collect(ctx: &ToolContext) -> Result<OwnerContext, BoxError> {
    let entries = ctx.run.tape.entries().await?;
    let mut context = OwnerContext {
        is_background_task: cortana_live::is_task(&ctx.run).then_some(true),
        ..Default::default()
    };
    enrich(&mut context, &entries, &ctx.call.id);
    Ok(context)
}

pub(super) async fn payload(
    ctx: &ToolContext,
    cwd: &str,
    command: &str,
) -> Result<String, BoxError> {
    Ok(serde_json::to_string(&Payload {
        context: collect(ctx).await?,
        cwd,
        command,
    })?)
}

/// Describes the pending browser action and its conversation for the risk judge.
pub(super) async fn browser_payload(
    ctx: &ToolContext,
    server: &str,
    target: &Target<'_>,
) -> Result<String, BoxError> {
    let context = collect(ctx).await?;
    let mut arguments_truncated = false;
    let mut arguments = clean_browser_arguments(target.arguments, &mut arguments_truncated);
    let serialized = arguments.to_string();
    if serialized.chars().nth(BROWSER_ARGUMENT_CHARS).is_some() {
        // A string preview keeps the outer JSON valid when the arguments exceed the budget.
        arguments = Value::String(visible_excerpt(&serialized, BROWSER_STRING_CHARS));
        arguments_truncated = true;
    }
    Ok(serde_json::to_string(&BrowserPayload {
        context,
        server,
        site: target.site,
        page: target.page,
        tool: target.name,
        arguments,
        arguments_truncated,
    })?)
}

fn clean_browser_arguments(value: &Value, truncated: &mut bool) -> Value {
    match value {
        Value::String(text) => Value::String(browser_excerpt(text, truncated)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| clean_browser_arguments(item, truncated))
                .collect(),
        ),
        Value::Object(fields) => {
            let mut cleaned = Map::new();
            for (key, value) in fields {
                let key = browser_excerpt(key, truncated);
                let value = clean_browser_arguments(value, truncated);
                *truncated |= cleaned.insert(key, value).is_some();
            }
            Value::Object(cleaned)
        }
        value => value.clone(),
    }
}

fn browser_excerpt(text: &str, truncated: &mut bool) -> String {
    let (excerpt, shortened) = bounded_excerpt(text, BROWSER_STRING_CHARS);
    *truncated |= shortened;
    excerpt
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
                    Some("retopic" | crate::pending_work::RESUME_SOURCE) => continue,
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
    bounded_excerpt(text, max).0
}

fn bounded_excerpt(text: &str, max: usize) -> (String, bool) {
    let mut chars = text
        .chars()
        .filter(|&ch| !invisible(ch) || matches!(ch, '\n' | '\t'))
        .skip_while(|ch| ch.is_whitespace());
    let excerpt = chars.by_ref().take(max).collect::<String>();
    (excerpt.trim_end().to_owned(), chars.next().is_some())
}

#[cfg(test)]
#[path = "judge_context_tests.rs"]
mod tests;
