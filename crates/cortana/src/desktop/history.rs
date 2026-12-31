use std::collections::{HashMap, HashSet, VecDeque};

use cortana_core::{AssistantMessage, EntryKind, Message, TapeEntry, ToolCall, ToolResult, Usage};
use cortana_store_sqlite::{SequencedEntry, conversation_reply_text};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    DESKTOP_TAPE, LEDGER_SUFFIX, TRACE_ARGUMENT_CHARS, TRACE_OUTPUT_CHARS, logical_tape,
    trace_excerpt,
};
use crate::{
    app::strip_interjection_frame,
    attachments::{EVENT as ATTACHMENT_EVENT, public_items},
    hub::{
        DESKTOP_CLARIFICATION_OWNER_EVENT, DESKTOP_CLARIFICATION_REPLY_EVENT, MOVE_IGNORE_FRAME,
        task_reply_id,
    },
    mcp_prompts::{clip, one_line},
    pending_work::RESUME_SOURCE,
    reply_context::ReplyTo,
    task_progress::{sanitize_error_summary, summarize_task_tool},
};

pub(crate) const REPLY_EVENT: &str = "desktop_reply";
const CLARIFICATION_OPEN_EVENT: &str = "topic_clarification_open";

#[derive(Default)]
pub(super) struct TaskDeliveries {
    delivered: HashMap<(u64, u64), Option<String>>,
    replies: HashSet<(u64, u64)>,
}

impl TaskDeliveries {
    pub(super) fn record_task_tape(&mut self, task_id: u64, entries: &[TapeEntry]) {
        let mut current_reply = None;
        for entry in entries {
            match &entry.kind {
                EntryKind::Anchor { name, .. } if name == "task" => current_reply = None,
                EntryKind::Event { name, .. } if name == "task_reply" => {
                    self.replies.insert((task_id, entry.id));
                    current_reply = Some(entry.id);
                }
                EntryKind::Event { name, data } if name == "task_delivered" => {
                    if let Some(reply_id) = entry.meta["task_reply_id"]
                        .as_u64()
                        .or_else(|| data.as_u64())
                        .or_else(|| current_reply.take())
                    {
                        let channel = entry.meta["channel"].as_str().map(str::to_owned);
                        self.delivered.insert((task_id, reply_id), channel);
                    }
                }
                _ => (),
            }
        }
    }

    fn shows_on_channel(
        &self,
        task_id: Option<u64>,
        reply_id: Option<u64>,
        fallback_channel: &str,
        target: &str,
    ) -> bool {
        if let (Some(task_id), Some(reply_id)) = (task_id, reply_id) {
            if let Some(channel) = self.delivered.get(&(task_id, reply_id)) {
                return channel.as_deref().unwrap_or(fallback_channel) == target;
            }
            if self.replies.contains(&(task_id, reply_id)) {
                return false;
            }
        }
        fallback_channel == target
    }
}

pub(super) fn task_entry_id(entry: &TapeEntry) -> Option<u64> {
    let EntryKind::Message(Message::Assistant(message)) = &entry.kind else {
        return None;
    };
    is_task(entry, message).then(|| {
        entry.meta["task_id"]
            .as_u64()
            .or_else(|| task_reply_id(&message.content))
    })?
}

#[derive(Serialize)]
struct Tool<'a> {
    name: &'a str,
    is_error: bool,
}

#[derive(Default, Serialize)]
pub(super) struct Timing {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) started_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) finished_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) duration_ms: Option<u64>,
}

impl Timing {
    pub(super) fn between(start: u64, end: u64) -> Self {
        let started_at = (start > 0).then_some(start);
        let finished_at = (end > 0 && end >= start).then_some(end);
        Self {
            started_at,
            finished_at,
            duration_ms: started_at.zip(finished_at).map(|(start, end)| end - start),
        }
    }
}

#[derive(Serialize)]
struct ToolTrace<'a> {
    call_id: &'a str,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    status: &'static str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    is_error: bool,
    #[serde(flatten)]
    timing: Timing,
    arguments: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    arguments_truncated: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    output: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    output_truncated: bool,
}

type ToolResults<'a> = HashMap<&'a str, (&'a ToolResult, u64)>;

impl<'a> ToolTrace<'a> {
    fn from_call(call: &'a ToolCall, at: u64, result: Option<(&ToolResult, u64)>) -> Self {
        let (arguments, arguments_truncated) =
            trace_excerpt(&call.arguments.to_string(), TRACE_ARGUMENT_CHARS);
        let (output, output_truncated) = result.map_or_else(Default::default, |(result, _)| {
            trace_excerpt(&result.content, TRACE_OUTPUT_CHARS)
        });
        Self {
            call_id: &call.id,
            name: &call.name,
            summary: summarize_turn_tool(&call.name, &call.arguments),
            status: match result {
                Some((result, _)) if result.is_error => "error",
                Some(_) => "done",
                None => "interrupted",
            },
            is_error: result.is_none_or(|(result, _)| result.is_error),
            timing: Timing::between(at, result.map_or(0, |(_, finished)| finished)),
            arguments,
            arguments_truncated,
            output,
            output_truncated,
        }
    }
}

/// Describe the target of a foreground conversation tool for Desktop progress.
pub(crate) fn summarize_turn_tool(name: &str, args: &Value) -> Option<String> {
    let args = args.as_object()?;
    let text = |key: &str| nonempty_string(args.get(key)?);
    let first = |keys: &[&str]| keys.iter().find_map(|key| text(key)).map(str::to_owned);
    let number = |key: &str| args.get(key)?.as_u64();
    let tape = || text("tape").and_then(logical_tape);
    let target = match name {
        "shell" => first(&["command"]),
        "file_read" => text("path").map(|path| match number("offset") {
            Some(offset) => format!("{path}:{offset}"),
            None => path.to_owned(),
        }),
        "file_write" | "file_edit" | "send_file" => first(&["path"]),
        "memory_learn" => first(&["topic"]),
        "memory" => {
            let command = text("command")?;
            Some(
                match (
                    command,
                    text("path"),
                    text("old_path").zip(text("new_path")),
                ) {
                    ("rename", _, Some((old, new))) => format!("rename {old} → {new}"),
                    (_, Some(path), _) => format!("{command} {path}"),
                    _ => command.to_owned(),
                },
            )
        }
        "memory_search" | "transcript_search" | "lark_search" => {
            let target = text("query")
                .or_else(|| text("conversation").and_then(logical_tape))
                .or_else(tape)
                .or_else(|| text("chat_name"))
                .or_else(|| text("chat_id"))?;
            if name == "memory_search"
                && text("category").is_some_and(|category| !category.eq_ignore_ascii_case("all"))
            {
                Some(format!("{} · {target}", text("category").unwrap()))
            } else {
                Some(target.to_owned())
            }
        }
        "transcript_read" => {
            let mut target = tape()?.to_owned();
            if let Some(id) = number("from_id").or_else(|| number("from")) {
                target.push_str(&format!(" #{id}"));
            }
            if let Some(offset) = number("char_offset") {
                target.push_str(&format!(" · 偏移 {offset}"));
            }
            Some(target)
        }
        "claude_code" | "codex" | "dsh" => first(&["title", "cwd", "session"]),
        "codex_sessions" | "dsh_sessions" => first(&["cwd", "session"]),
        "mcp_call" => {
            let (server, tool) = text("server")
                .zip(text("tool"))
                .or_else(|| text("name")?.split_once("__"))?;
            let mut target = format!("{server}/{tool}");
            if let Some(arguments) = args.get("arguments").and_then(Value::as_object)
                && let Some(detail) = ["query", "path", "url", "id"].into_iter().find_map(|key| {
                    short_line(arguments.get(key)?).filter(|value| value.chars().count() <= 60)
                })
            {
                target.push_str(" · ");
                target.push_str(detail);
            }
            Some(target)
        }
        "mcp_read" => first(&["uri", "server"]),
        "mcp_search" => first(&["query", "server"]),
        "skill" => {
            let name = text("name")?;
            Some(match text("path") {
                Some(path) => format!("{name}: {path}"),
                None => name.to_owned(),
            })
        }
        "task_create" => Some(if let Some(prompt) = text("prompt") {
            prompt.to_owned()
        } else if let Some(at) = text("at") {
            at.to_owned()
        } else if let Some(delay) = number("delay_minutes") {
            format!("{delay} 分钟后")
        } else if let Some(every) = number("every_minutes") {
            format!("每 {every} 分钟")
        } else {
            "后台任务".to_owned()
        }),
        "task_cancel" | "lark_unwatch" => number("id").map(|id| format!("#{id}")),
        "reply" => first(&["text"]),
        "lark_watch" => {
            let filters = [
                text("chat_name").or_else(|| text("chat_id")),
                text("sender_name").or_else(|| text("sender_id")),
                text("keyword"),
            ];
            let target = filters
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            (!target.is_empty()).then_some(target)
        }
        "lark_watches" => Some(match number("limit") {
            Some(limit) => format!("飞书监听 · 最多 {limit} 条"),
            None => "飞书监听".to_owned(),
        }),
        "lark_pending" => Some(match number("limit") {
            Some(limit) => format!("待处理消息 · 最多 {limit} 条"),
            None => "待处理消息".to_owned(),
        }),
        "lark_show" | "lark_mark_done" | "lark_reply" => first(&["message_id", "text"]),
        "lark_fetch_doc" => first(&["url"]),
        _ => ["query", "path", "url", "command", "title", "name"]
            .into_iter()
            .filter_map(|key| args.get(key))
            .find_map(short_line)
            .map(str::to_owned),
    }?;
    Some(clip(&one_line(&target), 120))
}

fn nonempty_string(value: &Value) -> Option<&str> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then_some(text)
}

fn short_line(value: &Value) -> Option<&str> {
    nonempty_string(value).filter(|text| !text.contains(['\n', '\r', '\u{2028}', '\u{2029}']))
}

#[derive(Serialize)]
struct StepTrace<'a> {
    step: usize,
    status: &'static str,
    #[serde(flatten)]
    timing: Timing,
    #[serde(skip_serializing_if = "Option::is_none")]
    llm_duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    compacted: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    reasoning: String,
    #[serde(skip_serializing_if = "str::is_empty")]
    note: &'a str,
    tools: Vec<ToolTrace<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
}

#[derive(Serialize)]
struct TurnTrace<'a> {
    status: &'static str,
    #[serde(flatten)]
    timing: Timing,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<Usage>,
    steps: Vec<StepTrace<'a>>,
}

#[derive(Clone, Copy)]
enum Following<'a> {
    Step,
    RunEnd { at: u64, data: &'a Value },
    Missing,
}

#[derive(Default)]
struct Progress<'a> {
    run: Option<&'a str>,
    started_at: u64,
    next_step_at: u64,
    step_offset: usize,
    compacted: bool,
    steps: Vec<StepTrace<'a>>,
    tools: Vec<Tool<'a>>,
}

impl<'a> Progress<'a> {
    fn record_step(
        &mut self,
        at: u64,
        message: &'a AssistantMessage,
        results: &ToolResults<'a>,
        following: Following<'a>,
    ) {
        let has_tools = !message.tool_calls.is_empty();
        let tools: Vec<_> = message
            .tool_calls
            .iter()
            .map(|call| ToolTrace::from_call(call, at, results.get(call.id.as_str()).copied()))
            .collect();
        let interrupted = tools.iter().any(|tool| tool.status == "interrupted");
        let run_status = match following {
            Following::RunEnd { data, .. } => data["status"].as_str(),
            _ => None,
        };
        let run_error = run_status == Some("error");
        let finished_at = match following {
            Following::RunEnd { at, .. } if run_error => at,
            _ if !has_tools => at,
            _ if tools.iter().all(|tool| tool.timing.finished_at.is_some()) => tools
                .iter()
                .filter_map(|tool| tool.timing.finished_at)
                .max()
                .unwrap_or(0),
            _ => 0,
        };
        let reasoning = message
            .provider_data
            .as_ref()
            .and_then(|data| {
                ["reasoning_content", "reasoning"]
                    .into_iter()
                    .filter_map(|key| data[key].as_str())
                    .find(|text| !text.trim().is_empty())
            })
            .map_or_else(String::new, |text| clip(text, 16_000));
        let step = StepTrace {
            step: self.step_offset + self.steps.len() + 1,
            status: if run_error {
                "error"
            } else if interrupted || run_status == Some("interrupted") {
                "interrupted"
            } else {
                "done"
            },
            timing: Timing::between(self.next_step_at, finished_at),
            llm_duration_ms: Timing::between(self.next_step_at, at).duration_ms,
            compacted: std::mem::take(&mut self.compacted),
            reasoning,
            note: if has_tools
                && matches!(following, Following::Step)
                && !message.content.trim().is_empty()
            {
                &message.content
            } else {
                ""
            },
            tools,
            error: match following {
                Following::RunEnd { data, .. } if run_error => {
                    data["error"].as_str().filter(|error| !error.is_empty())
                }
                _ => None,
            },
        };
        self.next_step_at = step.timing.finished_at.unwrap_or(at);
        self.steps.push(step);
    }

    fn take_segment(&mut self) -> Option<(Vec<Tool<'a>>, TurnTrace<'a>)> {
        let steps = std::mem::take(&mut self.steps);
        let tools = std::mem::take(&mut self.tools);
        let last = steps.last()?;
        let started_at = self.started_at;
        self.step_offset += steps.len();
        self.started_at = self.next_step_at;
        let status = if steps.iter().any(|step| step.status == "error") {
            "error"
        } else if steps.iter().any(|step| step.status == "interrupted") {
            "interrupted"
        } else {
            "ok"
        };
        let end = last.timing.finished_at.unwrap_or(0);
        let visible = status != "ok"
            || steps.len() > 1
            || steps.iter().any(|step| {
                step.step > 1
                    || step.compacted
                    || !step.reasoning.is_empty()
                    || !step.note.is_empty()
                    || !step.tools.is_empty()
                    || step.error.is_some()
            });
        let trace = visible.then(|| TurnTrace {
            status,
            timing: Timing::between(started_at, end),
            usage: None,
            steps,
        })?;
        Some((tools, trace))
    }

    fn take_trace(&mut self, following: Following<'a>, has_tools: bool) -> Option<TurnTrace<'a>> {
        let steps = std::mem::take(&mut self.steps);
        let last = steps.last()?;
        let started_at = self.started_at;
        self.step_offset += steps.len();
        self.started_at = self.next_step_at;
        let (status, end, usage) = match following {
            Following::RunEnd { at, data } => {
                let status = match data["status"].as_str() {
                    Some("error") => "error",
                    Some("interrupted") => "interrupted",
                    _ => "ok",
                };
                let usage = serde_json::from_value::<Usage>(data["usage"].clone())
                    .ok()
                    .filter(|usage| *usage != Usage::default());
                (status, at, usage)
            }
            _ if has_tools => ("interrupted", 0, None),
            _ => ("ok", last.timing.finished_at.unwrap_or(0), None),
        };
        let visible = status != "ok"
            || steps.len() > 1
            || steps.iter().any(|step| {
                step.step > 1
                    || step.compacted
                    || !step.reasoning.is_empty()
                    || !step.note.is_empty()
                    || !step.tools.is_empty()
                    || step.error.is_some()
            });
        visible.then(|| TurnTrace {
            status,
            timing: Timing::between(started_at, end),
            usage,
            steps,
        })
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn history(entries: &[SequencedEntry], before: Option<u64>, limit: usize) -> Value {
    history_for_channel(entries, None, &TaskDeliveries::default(), before, limit)
}

type OwnerTarget = (u64, String);
type HistoryRow = (u64, Value, Option<OwnerTarget>);

pub(super) fn history_for_channel(
    entries: &[SequencedEntry],
    target_channel: Option<&str>,
    deliveries: &TaskDeliveries,
    before: Option<u64>,
    limit: usize,
) -> Value {
    let mut tapes: HashMap<_, Vec<_>> = HashMap::new();
    for entry in entries {
        tapes.entry(entry.tape.as_str()).or_default().push(entry);
    }
    let mut items: Vec<HistoryRow> = Vec::new();
    for (tape, entries) in tapes {
        if tape.ends_with(LEDGER_SUFFIX) {
            items.extend(
                ledger_history(&entries, target_channel, before, limit)
                    .into_iter()
                    .map(|(seq, item)| (seq, item, None)),
            );
        } else {
            items.extend(tape_history(
                tape,
                &entries,
                target_channel,
                deliveries,
                before,
                limit,
            ));
        }
    }
    items.sort_unstable_by_key(|(seq, _, _)| *seq);
    let mut active_owner: Option<u64> = None;
    for (seq, item, owner_target) in &mut items {
        if item["role"] == "owner" {
            active_owner = Some(*seq);
        } else if let Some((target_id, target_text)) = owner_target {
            if active_owner != Some(*target_id) {
                item["in_reply_to"] = json!({
                    "id": target_id,
                    "role": "owner",
                    "text": target_text,
                });
            }
            active_owner = Some(*target_id);
        } else {
            active_owner = None;
        }
    }
    let more = items.len() > limit;
    let skip = items.len().saturating_sub(limit);
    let items: Vec<_> = items
        .into_iter()
        .skip(skip)
        .map(|(_, item, _)| item)
        .collect();
    json!({"items": items, "more": more})
}

/// Resolve through the same projection as history. An ID in a shared tape
/// alone does not prove the owner saw that particular entry on Desktop.
pub(super) fn reply_target(
    entries: &[SequencedEntry],
    deliveries: &TaskDeliveries,
    row: &SequencedEntry,
) -> Option<ReplyTo> {
    let seq = row.seq;
    if row.tape.ends_with(LEDGER_SUFFIX) {
        return None;
    }
    let page = history_for_channel(
        entries,
        Some(DESKTOP_TAPE),
        deliveries,
        Some(seq.checked_add(1)?),
        1,
    );
    let item = &page["items"][0];
    if item["id"] != seq {
        return None;
    }
    let mut text = item["text"].as_str()?.to_owned();
    if let Some(files) = item["attachments"].as_array() {
        for file in files {
            if let Some(name) = file["name"].as_str() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&format!("[附件] {name}"));
            }
        }
    }
    if text.trim().is_empty() {
        return None;
    }
    Some(ReplyTo::desktop(
        seq.try_into().ok()?,
        row.entry.id,
        item["role"] == "cortana",
        &text,
    ))
}

fn default_channel_for_tape(tape: &str) -> &str {
    logical_tape(tape).unwrap_or(tape)
}

fn entry_channel<'a>(entry: &'a TapeEntry, default_channel: &'a str) -> &'a str {
    entry.meta["channel"].as_str().unwrap_or(default_channel)
}

fn matches_target(channel: &str, target: Option<&str>) -> bool {
    target.is_none_or(|target| channel == target)
}

fn ledger_history(
    entries: &[&SequencedEntry],
    target_channel: Option<&str>,
    before: Option<u64>,
    limit: usize,
) -> VecDeque<(u64, Value)> {
    let mut items = VecDeque::new();
    if target_channel != Some(DESKTOP_TAPE) {
        return items;
    }
    let first_hidden =
        entries.partition_point(|entry| before.is_none_or(|before| entry.seq < before));
    for row in &entries[..first_hidden] {
        let entry = &row.entry;
        let visible = match &entry.kind {
            EntryKind::Event { name, data } if name == DESKTOP_CLARIFICATION_OWNER_EVENT => {
                let text = data["text"].as_str().unwrap_or("");
                let mut item = json!({
                    "id": row.seq,
                    "at": entry.at,
                    "role": "owner",
                    "text": text,
                });
                if let Some(files) = data["attachments"].as_array()
                    && !files.is_empty()
                {
                    item["attachments"] = Value::Array(files.clone());
                }
                Some(item)
            }
            EntryKind::Event { name, data }
                if name == CLARIFICATION_OPEN_EVENT
                    && data["asked_channel"].as_str() == Some(DESKTOP_TAPE) =>
            {
                data["prompt_text"]
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
                    .map(|text| {
                        json!({
                            "id": row.seq,
                            "at": entry.at,
                            "role": "cortana",
                            "text": text,
                        })
                    })
            }
            EntryKind::Event { name, data } if name == DESKTOP_CLARIFICATION_REPLY_EVENT => {
                data["text"]
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
                    .map(|text| {
                        json!({
                            "id": row.seq,
                            "at": entry.at,
                            "role": "cortana",
                            "text": text,
                        })
                    })
            }
            _ => None,
        };
        if let Some(mut item) = visible {
            // Temporary clarification records have no conversation entry to route to.
            item["replyable"] = json!(false);
            if items.len() > limit {
                items.pop_front();
            }
            items.push_back((row.seq, item));
        }
    }
    items
}

fn owner_preview(item: &Value) -> Option<String> {
    let mut text = item["text"].as_str().unwrap_or_default().to_owned();
    if let Some(files) = item["attachments"].as_array() {
        for file in files {
            if let Some(name) = file["name"].as_str() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&format!("[附件] {name}"));
            }
        }
    }
    (!text.trim().is_empty()).then(|| clip(&text, 200))
}

fn tape_history(
    tape: &str,
    entries: &[&SequencedEntry],
    target_channel: Option<&str>,
    deliveries: &TaskDeliveries,
    before: Option<u64>,
    limit: usize,
) -> VecDeque<HistoryRow> {
    let mut items = VecDeque::new();
    let mut progress = Progress::default();
    let default_channel = default_channel_for_tape(tape);
    let mut active_channel = default_channel;
    let mut current_owner: Option<OwnerTarget> = None;
    let mut owner_answered = false;
    // Attachment events may follow the last visible page item.
    let attachments: HashMap<_, _> = entries
        .iter()
        .filter_map(|row| match &row.entry.kind {
            EntryKind::Event { name, data } if name == ATTACHMENT_EVENT => {
                Some((data["user_entry_id"].as_u64()?, data))
            }
            _ => None,
        })
        .collect();
    let first_hidden =
        entries.partition_point(|entry| before.is_none_or(|before| entry.seq < before));
    for (index, row) in entries[..first_hidden].iter().enumerate() {
        let entry = &row.entry;
        if entry.meta["source"] == "retopic" {
            continue;
        }
        let entry_run = entry.meta["run_id"].as_str();
        let same_run = entry_run.is_some() && entry_run == progress.run;
        if let Some(id) = entry_run
            && !same_run
            && !matches!(entry.kind, EntryKind::Message(Message::Assistant(_)))
        {
            progress = Progress {
                run: Some(id),
                ..Default::default()
            };
            if let Some(channel) = entry.meta["channel"].as_str() {
                active_channel = channel;
            }
        }
        let item =
            |role, text: &str| json!({"id": row.seq, "at": entry.at, "role": role, "text": text});
        let assistant = |text: &str, tools: &[Tool<'_>]| {
            let mut item = item("cortana", text);
            if !tools.is_empty() {
                item["tools"] = json!(tools);
            }
            item
        };
        let mut visible_target: Option<(u64, String)> = None;
        let visible = match &entry.kind {
            EntryKind::Message(Message::User(text)) if text == MOVE_IGNORE_FRAME => None,
            EntryKind::Message(Message::User(_)) if internal_user(entry) => {
                if let Some(channel) = entry.meta["channel"].as_str() {
                    active_channel = channel;
                } else if !same_run || progress.started_at == 0 {
                    active_channel = default_channel;
                }
                if !matches_target(active_channel, target_channel) {
                    current_owner = None;
                }
                owner_answered = false;
                if !same_run {
                    progress = Progress {
                        run: entry_run,
                        started_at: entry.at,
                        ..Default::default()
                    };
                } else if progress.started_at == 0 {
                    progress.started_at = entry.at;
                }
                progress.next_step_at = entry.at;
                None
            }
            EntryKind::Message(Message::User(text)) => {
                let channel = entry_channel(entry, default_channel);
                let switched = channel != active_channel;
                active_channel = channel;
                let (text, interjected) = if let Some(text) = strip_interjection_frame(text) {
                    if switched {
                        progress = Progress {
                            run: entry_run,
                            started_at: entry.at,
                            next_step_at: entry.at,
                            compacted: same_run && progress.compacted,
                            ..Default::default()
                        };
                    } else {
                        if progress.steps.is_empty() {
                            progress.started_at = entry.at;
                        }
                        progress.next_step_at = entry.at;
                    }
                    (text, true)
                } else {
                    progress = Progress {
                        run: entry_run,
                        started_at: entry.at,
                        next_step_at: entry.at,
                        compacted: same_run && progress.compacted,
                        ..Default::default()
                    };
                    (text.as_str(), false)
                };
                if !matches_target(channel, target_channel) {
                    current_owner = None;
                    owner_answered = false;
                    None
                } else {
                    let mut visible = if let Some(display) = entry.meta["display_text"].as_str() {
                        let mut visible = item("owner", display);
                        if let Some(files) = entry.meta["display_attachments"].as_array() {
                            if !files.is_empty() {
                                visible["attachments"] = Value::Array(files.clone());
                            }
                        } else if let Some(data) = attachments.get(&entry.id) {
                            let files = public_items(data);
                            if !files.is_empty() {
                                visible["attachments"] = json!(files);
                            }
                        }
                        visible
                    } else {
                        let mut visible = item("owner", text);
                        if let Some(data) = attachments.get(&entry.id)
                            && let Some(caption) = data["caption"].as_str()
                        {
                            let files = public_items(data);
                            if !files.is_empty() {
                                visible["text"] = json!(caption);
                                visible["attachments"] = json!(files);
                            }
                        }
                        visible
                    };
                    if interjected {
                        visible["interjected"] = json!(true);
                    }
                    current_owner = owner_preview(&visible).map(|preview| (row.seq, preview));
                    owner_answered = false;
                    Some(visible)
                }
            }
            EntryKind::Message(Message::Assistant(message)) if is_task(entry, message) => {
                let task_id = entry.meta["task_id"]
                    .as_u64()
                    .or_else(|| task_reply_id(&message.content));
                let reply_id = entry.meta["task_reply_id"].as_u64();
                let show = match target_channel {
                    Some(target) => deliveries.shows_on_channel(
                        task_id,
                        reply_id,
                        entry_channel(entry, default_channel),
                        target,
                    ),
                    None => true,
                };
                (show && !message.content.trim().is_empty()).then(|| {
                    let mut visible = item("cortana", &message.content);
                    visible["source"] = json!("task");
                    if let Some(id) = task_id {
                        visible["task"] = json!(id);
                    }
                    if let Some(reply_id) = reply_id {
                        visible["task_reply_id"] = json!(reply_id);
                    }
                    visible
                })
            }
            EntryKind::Message(Message::Assistant(message)) => {
                if entry_run != progress.run {
                    progress.run = entry_run;
                    progress.compacted = false;
                    if let Some(channel) = entry.meta["channel"].as_str() {
                        active_channel = channel;
                    }
                }
                if !matches_target(active_channel, target_channel) {
                    let tail = &entries[index + 1..];
                    let following = after_step(tail, progress.run);
                    let has_tools = !message.tool_calls.is_empty();
                    let terminal = !message.content.trim().is_empty()
                        && !(has_tools && matches!(following, Following::Step));
                    if terminal {
                        owner_answered = true;
                    }
                    None
                } else {
                    // The page cursor applies to visible messages, not their supporting records.
                    let tail = &entries[index + 1..];
                    let has_tools = !message.tool_calls.is_empty();
                    let before_interjection = (has_tools || message.content.trim().is_empty())
                        && flushes_before_interjection(
                            tail,
                            progress.run,
                            default_channel,
                            target_channel,
                        );
                    let following = if before_interjection {
                        Following::Step
                    } else {
                        after_step(tail, progress.run)
                    };
                    let results = if has_tools {
                        batch_results(tail, progress.run)
                    } else {
                        HashMap::new()
                    };
                    progress.record_step(entry.at, message, &results, following);
                    let terminal = !before_interjection
                        && !message.content.trim().is_empty()
                        && !(has_tools && matches!(following, Following::Step));
                    if has_tools {
                        progress.tools.extend(message.tool_calls.iter().map(|call| {
                            Tool {
                                name: &call.name,
                                is_error: results
                                    .get(call.id.as_str())
                                    .is_none_or(|(result, _)| result.is_error),
                            }
                        }));
                    }
                    if terminal {
                        visible_target = current_owner.clone().filter(|_| !owner_answered);
                        owner_answered = true;
                        let mut visible = assistant(&message.content, &progress.tools);
                        if let Some(trace) = progress.take_trace(following, has_tools) {
                            visible["trace"] = json!(trace);
                        }
                        progress.tools.clear();
                        progress.steps.clear();
                        Some(visible)
                    } else if before_interjection {
                        progress.take_segment().map(|(tools, trace)| {
                            visible_target = current_owner.clone().filter(|_| !owner_answered);
                            let mut visible = assistant("", &tools);
                            visible["source"] = json!("progress");
                            visible["replyable"] = json!(false);
                            visible["trace"] = json!(trace);
                            visible
                        })
                    } else {
                        if !has_tools {
                            progress.tools.clear();
                            progress.steps.clear();
                        }
                        None
                    }
                }
            }
            EntryKind::Event { name, data } if name == REPLY_EVENT => {
                let channel = entry_channel(entry, default_channel);
                if !matches_target(channel, target_channel) {
                    None
                } else {
                    data.as_str().map(|text| {
                        visible_target = current_owner.clone().filter(|_| !owner_answered);
                        let mut visible = item("cortana", &conversation_reply_text(text));
                        visible["source"] = json!("reply");
                        if let Some((tools, trace)) = progress.take_segment() {
                            if !tools.is_empty() {
                                visible["tools"] = json!(tools);
                            }
                            visible["trace"] = json!(trace);
                        }
                        visible
                    })
                }
            }
            EntryKind::Event { name, .. } if name == "run" => {
                progress = Progress::default();
                active_channel = default_channel;
                None
            }
            EntryKind::Anchor { name, .. } if name == "compact" && entry_run.is_some() => {
                progress.compacted = true;
                progress.next_step_at = entry.at;
                None
            }
            EntryKind::Anchor { .. } if !same_run => {
                progress = Progress::default();
                active_channel = default_channel;
                current_owner = None;
                owner_answered = false;
                None
            }
            _ => None,
        };
        if let Some(mut item) = visible {
            if item["role"] == "owner"
                && let Some(value) = entry.meta.get("reply_to")
                && let Ok(reply) = ReplyTo::deserialize(value)
                && let Some(preview) = reply.desktop_preview()
            {
                item["reply_to"] = preview;
            }
            if items.len() > limit {
                items.pop_front();
            }
            items.push_back((row.seq, item, visible_target));
        }
    }
    items
}

pub(super) fn is_task(entry: &TapeEntry, message: &AssistantMessage) -> bool {
    entry.meta["source"] == "task"
        || (entry.meta.is_null() && task_reply_id(&message.content).is_some())
}

pub(super) fn internal_user(entry: &TapeEntry) -> bool {
    matches!(
        entry.meta["source"].as_str(),
        Some(crate::approvals::SOURCE | RESUME_SOURCE)
    )
}

fn flushes_before_interjection(
    entries: &[&SequencedEntry],
    run: Option<&str>,
    default_channel: &str,
    target_channel: Option<&str>,
) -> bool {
    for row in entries {
        let entry = &row.entry;
        if entry.meta["source"] == "retopic" {
            continue;
        }
        if matches!(&entry.kind, EntryKind::Message(Message::Assistant(message)) if !is_task(entry, message))
        {
            return false;
        }
        let entry_run = entry.meta["run_id"].as_str();
        if entry_run.is_some() && entry_run != run {
            return false;
        }
        match &entry.kind {
            EntryKind::Event { name, data } if name == REPLY_EVENT => {
                let channel = entry_channel(entry, default_channel);
                if matches_target(channel, target_channel) && data.as_str().is_some() {
                    return false;
                }
            }
            EntryKind::Message(Message::User(text)) => {
                if internal_user(entry) || text == MOVE_IGNORE_FRAME {
                    continue;
                }
                if strip_interjection_frame(text).is_some() {
                    let channel = entry_channel(entry, default_channel);
                    if matches_target(channel, target_channel) {
                        return true;
                    }
                } else {
                    return false;
                }
            }
            EntryKind::Event { name, .. } if name == "run" => return false,
            EntryKind::Anchor { .. } if entry_run.is_none() => return false,
            _ => (),
        }
    }
    false
}

fn after_step<'a>(entries: &[&'a SequencedEntry], run: Option<&str>) -> Following<'a> {
    for row in entries {
        let entry = &row.entry;
        if entry.meta["source"] == "retopic" {
            continue;
        }
        // A continuation may start recording with an assistant under a new run ID.
        if matches!(&entry.kind, EntryKind::Message(Message::Assistant(message)) if !is_task(entry, message))
        {
            return Following::Step;
        }
        let entry_run = entry.meta["run_id"].as_str();
        if entry_run.is_some() && entry_run != run {
            break;
        }
        match &entry.kind {
            EntryKind::Message(Message::User(text))
                if !internal_user(entry)
                    && text != MOVE_IGNORE_FRAME
                    && strip_interjection_frame(text).is_none() =>
            {
                break;
            }
            EntryKind::Anchor { .. } if entry_run.is_none() => break,
            EntryKind::Event { name, data } if name == "run" => {
                if data["run_id"].as_str().is_none_or(|id| Some(id) == run) {
                    return Following::RunEnd { at: entry.at, data };
                }
                break;
            }
            _ => (),
        }
    }
    Following::Missing
}

fn batch_results<'a>(entries: &[&'a SequencedEntry], run: Option<&str>) -> ToolResults<'a> {
    let mut results = HashMap::new();
    for row in entries {
        let entry = &row.entry;
        if entry.meta["source"] == "retopic" {
            continue;
        }
        if entry.meta["run_id"]
            .as_str()
            .is_some_and(|id| Some(id) != run)
        {
            break;
        }
        match &entry.kind {
            EntryKind::Message(Message::Tool(result)) => {
                results.insert(result.call_id.as_str(), (result, entry.at));
            }
            EntryKind::Event { name, .. } if name == "run" => break,
            EntryKind::Event { .. } => (),
            EntryKind::Message(Message::Assistant(message)) if is_task(entry, message) => (),
            _ => break,
        }
    }
    results
}

#[derive(Serialize)]
struct TaskToolTrace<'a> {
    call_id: &'a str,
    name: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    status: &'static str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    is_error: bool,
    #[serde(flatten)]
    timing: Timing,
}

impl<'a> TaskToolTrace<'a> {
    fn from_call(call: &'a ToolCall, at: u64, result: Option<(&ToolResult, u64)>) -> Self {
        Self {
            call_id: &call.id,
            name: &call.name,
            summary: summarize_task_tool(&call.name, &call.arguments),
            status: match result {
                Some((result, _)) if result.is_error => "error",
                Some(_) => "done",
                None => "interrupted",
            },
            is_error: result.is_none_or(|(result, _)| result.is_error),
            timing: Timing::between(at, result.map_or(0, |(_, finished)| finished)),
        }
    }
}

#[derive(Serialize)]
struct TaskStepTrace<'a> {
    step: usize,
    status: &'static str,
    #[serde(flatten)]
    timing: Timing,
    #[serde(skip_serializing_if = "Option::is_none")]
    llm_duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    compacted: bool,
    tools: Vec<TaskToolTrace<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct TaskTrace<'a> {
    status: &'static str,
    #[serde(flatten)]
    timing: Timing,
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<Usage>,
    steps: Vec<TaskStepTrace<'a>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    resumed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scheduled_at: Option<i64>,
}

/// Reconstruct the execution trace of one scheduled task occurrence from `cortana:task:{id}`.
///
/// Each occurrence begins at `Anchor("task")` and may contain multiple `run_id`s when an
/// interrupted occurrence was resumed after restart. Uses allowlist-only minimal disclosure for
/// tool summaries and omits raw tool arguments, outputs, chain-of-thought reasoning, and notes.
pub(super) fn task_trace(
    entries: &[TapeEntry],
    reply_id: Option<u64>,
    only_if_single: bool,
) -> Value {
    let anchors: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            matches!(&entry.kind, EntryKind::Anchor { name, .. } if name == "task").then_some(index)
        })
        .collect();
    if anchors.is_empty() {
        return json!({"trace": Value::Null});
    }
    if reply_id.is_none() && only_if_single && anchors.len() > 1 {
        return json!({
            "trace": {
                "status": "ok",
                "ambiguous": true,
                "runs": anchors.len(),
                "steps": [],
            }
        });
    }
    let slice_for = |occurrence_index: usize| {
        let start = anchors[occurrence_index];
        let end = anchors
            .get(occurrence_index + 1)
            .copied()
            .unwrap_or(entries.len());
        (&entries[start], &entries[start + 1..end])
    };
    let selected = if let Some(target_reply_id) = reply_id {
        (0..anchors.len()).find_map(|index| {
            let (anchor, body) = slice_for(index);
            body.iter()
                .any(|entry| {
                    entry.id == target_reply_id
                        && matches!(&entry.kind, EntryKind::Event { name, .. } if name == "task_reply")
                })
                .then_some((anchor, body))
        })
    } else {
        Some(slice_for(anchors.len() - 1))
    };
    let Some((anchor, body)) = selected else {
        return json!({"trace": Value::Null});
    };

    let scheduled_at = anchor.meta.get("scheduled_at").and_then(Value::as_i64);
    let mut run_ids: Vec<&str> = Vec::new();
    let mut steps: Vec<TaskStepTrace<'_>> = Vec::new();
    let mut current_run: Option<&str> = None;
    let mut next_step_at: u64 = 0;
    let mut compacted = false;
    let mut total_usage = Usage::default();
    let mut started_at: u64 = 0;
    let mut finished_at: u64 = 0;
    let mut last_run: Option<(u64, &Value)> = None;
    let mut found_reply_id: Option<u64> = None;
    let mut reply_at: u64 = 0;
    let mut had_step_in_run = false;

    for (index, entry) in body.iter().enumerate() {
        let entry_run = entry.meta["run_id"].as_str();
        if let Some(id) = entry_run
            && !id.is_empty()
            && !run_ids.contains(&id)
        {
            run_ids.push(id);
        }
        let same_run = entry_run.is_some() && entry_run == current_run;
        if let Some(id) = entry_run
            && !same_run
        {
            current_run = Some(id);
            next_step_at = entry.at;
            compacted = false;
            last_run = None;
            had_step_in_run = false;
        }
        match &entry.kind {
            EntryKind::Message(Message::User(_)) => {
                if started_at == 0 {
                    started_at = entry.at;
                }
                next_step_at = entry.at;
            }
            EntryKind::Anchor { name, .. } if name == "compact" && entry_run.is_some() => {
                compacted = true;
                next_step_at = entry.at;
            }
            EntryKind::Message(Message::Assistant(message)) => {
                if started_at == 0 {
                    started_at = entry.at;
                }
                let tail = &body[index + 1..];
                let following = after_task_step(tail, current_run);
                let has_tools = !message.tool_calls.is_empty();
                let results = if has_tools {
                    task_batch_results(tail, current_run)
                } else {
                    HashMap::new()
                };
                let tools: Vec<_> = message
                    .tool_calls
                    .iter()
                    .map(|call| {
                        TaskToolTrace::from_call(
                            call,
                            entry.at,
                            results.get(call.id.as_str()).copied(),
                        )
                    })
                    .collect();
                let interrupted = tools.iter().any(|tool| tool.status == "interrupted");
                let run_status = match following {
                    Following::RunEnd { data, .. } => data["status"].as_str(),
                    _ => None,
                };
                let run_error = run_status == Some("error");
                let run_interrupted = run_status == Some("interrupted");
                // When every tool in this step finished and a subsequent model call failed or was
                // interrupted, keep the completed tool step as "done" and append a dedicated
                // error/interrupted step.
                let split_next = has_tools && !interrupted && (run_error || run_interrupted);
                let step_finished_at = if !has_tools {
                    match following {
                        Following::RunEnd { at, .. } if run_error || run_interrupted => at,
                        _ => entry.at,
                    }
                } else if split_next || (!run_error && !interrupted) {
                    if tools.iter().all(|tool| tool.timing.finished_at.is_some()) {
                        tools
                            .iter()
                            .filter_map(|tool| tool.timing.finished_at)
                            .max()
                            .unwrap_or(0)
                    } else {
                        0
                    }
                } else {
                    match following {
                        Following::RunEnd { at, .. } => at,
                        _ => 0,
                    }
                };
                let step_status = if split_next {
                    "done"
                } else if run_error {
                    "error"
                } else if interrupted || run_interrupted {
                    "interrupted"
                } else {
                    "done"
                };
                let step_error = if split_next {
                    None
                } else {
                    match following {
                        Following::RunEnd { data, .. } if run_error => {
                            data["error"].as_str().and_then(sanitize_error_summary)
                        }
                        _ => None,
                    }
                };
                let step = TaskStepTrace {
                    step: steps.len() + 1,
                    status: step_status,
                    timing: Timing::between(next_step_at, step_finished_at),
                    llm_duration_ms: Timing::between(next_step_at, entry.at).duration_ms,
                    compacted: std::mem::take(&mut compacted),
                    tools,
                    error: step_error,
                };
                let after_this = step.timing.finished_at.unwrap_or(entry.at);
                if let Some(end) = step.timing.finished_at {
                    finished_at = finished_at.max(end);
                }
                steps.push(step);
                next_step_at = after_this;
                had_step_in_run = true;

                if split_next && let Following::RunEnd { at: end_at, data } = following {
                    let tail_step = TaskStepTrace {
                        step: steps.len() + 1,
                        status: if run_error { "error" } else { "interrupted" },
                        timing: Timing::between(after_this, end_at),
                        llm_duration_ms: None,
                        compacted: false,
                        tools: Vec::new(),
                        error: run_error
                            .then(|| data["error"].as_str().and_then(sanitize_error_summary))
                            .flatten(),
                    };
                    finished_at = finished_at.max(end_at);
                    next_step_at = end_at;
                    steps.push(tail_step);
                }
            }
            EntryKind::Event { name, data } if name == "run" => {
                if started_at == 0 {
                    started_at = entry.at;
                }
                finished_at = finished_at.max(entry.at);
                last_run = Some((entry.at, data));
                if let Ok(usage) = serde_json::from_value::<Usage>(data["usage"].clone()) {
                    total_usage.input_tokens =
                        total_usage.input_tokens.saturating_add(usage.input_tokens);
                    total_usage.output_tokens = total_usage
                        .output_tokens
                        .saturating_add(usage.output_tokens);
                }
                if !had_step_in_run
                    && let Some(raw_status @ ("error" | "interrupted")) = data["status"].as_str()
                {
                    let status = if raw_status == "error" {
                        "error"
                    } else {
                        "interrupted"
                    };
                    steps.push(TaskStepTrace {
                        step: steps.len() + 1,
                        status,
                        timing: Timing::between(next_step_at, entry.at),
                        llm_duration_ms: None,
                        compacted: std::mem::take(&mut compacted),
                        tools: Vec::new(),
                        error: (status == "error")
                            .then(|| data["error"].as_str().and_then(sanitize_error_summary))
                            .flatten(),
                    });
                    had_step_in_run = true;
                }
            }
            EntryKind::Event { name, .. } if name == "task_reply" => {
                found_reply_id = Some(entry.id);
                reply_at = entry.at;
            }
            _ => (),
        }
    }

    if steps.is_empty() {
        return json!({"trace": Value::Null});
    }

    let status = match last_run.and_then(|(_, data)| data["status"].as_str()) {
        Some("error") => "error",
        Some("ok") => "ok",
        Some("interrupted") => "interrupted",
        _ => {
            if steps.last().is_some_and(|step| step.status == "error") {
                "error"
            } else if found_reply_id.is_some()
                && steps.last().is_some_and(|step| step.status == "done")
            {
                "ok"
            } else {
                "interrupted"
            }
        }
    };
    let end = if finished_at > 0 {
        finished_at
    } else {
        reply_at
    };
    let trace = TaskTrace {
        status,
        timing: Timing::between(started_at, end),
        usage: (total_usage != Usage::default()).then_some(total_usage),
        steps,
        resumed: run_ids.len() > 1,
        reply_id: found_reply_id,
        scheduled_at,
    };
    json!({"trace": trace})
}

fn after_task_step<'a>(entries: &'a [TapeEntry], run: Option<&str>) -> Following<'a> {
    for entry in entries {
        let entry_run = entry.meta["run_id"].as_str();
        if entry_run.is_some() && entry_run != run {
            break;
        }
        match &entry.kind {
            EntryKind::Message(Message::Assistant(_)) => return Following::Step,
            EntryKind::Event { name, data } if name == "run" => {
                if data["run_id"].as_str().is_none_or(|id| Some(id) == run) {
                    return Following::RunEnd { at: entry.at, data };
                }
                break;
            }
            EntryKind::Anchor { name, .. } if name == "task" => break,
            _ => (),
        }
    }
    Following::Missing
}

fn task_batch_results<'a>(entries: &'a [TapeEntry], run: Option<&str>) -> ToolResults<'a> {
    let mut results = HashMap::new();
    for entry in entries {
        if entry.meta["run_id"]
            .as_str()
            .is_some_and(|id| Some(id) != run)
        {
            break;
        }
        match &entry.kind {
            EntryKind::Message(Message::Tool(result)) => {
                results.insert(result.call_id.as_str(), (result, entry.at));
            }
            EntryKind::Event { name, .. } if name == "run" => break,
            EntryKind::Event { .. } => (),
            _ => break,
        }
    }
    results
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(entries: impl IntoIterator<Item = (u64, EntryKind, Value)>) -> Vec<SequencedEntry> {
        entries
            .into_iter()
            .enumerate()
            .map(|(index, (at, kind, meta))| {
                let id = index as u64 + 1;
                SequencedEntry {
                    seq: id,
                    tape: "desktop".into(),
                    entry: TapeEntry { id, at, kind, meta },
                }
            })
            .collect()
    }

    fn assistant(
        content: &str,
        provider_data: Option<Value>,
        tool_calls: Vec<ToolCall>,
    ) -> EntryKind {
        EntryKind::Message(Message::Assistant(AssistantMessage {
            content: content.into(),
            provider_data,
            tool_calls,
        }))
    }

    fn call(id: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: format!("tool_{id}"),
            arguments,
        }
    }

    fn result(id: &str, content: String, is_error: bool) -> EntryKind {
        EntryKind::Message(Message::Tool(ToolResult {
            call_id: id.into(),
            name: format!("tool_{id}"),
            content,
            is_error,
            images: Vec::new(),
        }))
    }

    #[test]
    fn history_follows_continued_run_ids_and_hides_restart_notes() {
        for note in [false, true] {
            let original = json!({"run_id":"original", "channel":"desktop"});
            let resumed = json!({"run_id":"resumed"});
            let mut entries = vec![(
                100,
                EntryKind::Message(Message::User("Check the backup".into())),
                original,
            )];
            if note {
                entries.push((
                    120,
                    EntryKind::Message(Message::User("Verify interrupted side effects".into())),
                    json!({"run_id":"resumed", "source":"resume", "channel":"desktop"}),
                ));
            } else {
                entries.extend([
                    (
                        110,
                        assistant("Checking", None, vec![call("first", json!({}))]),
                        json!({"run_id":"original"}),
                    ),
                    (
                        115,
                        result("first", "Old result".into(), false),
                        json!({"run_id":"original"}),
                    ),
                ]);
            }
            entries.extend([
                (130, assistant("", None, vec![call("verify", json!({}))]), resumed.clone()),
                (140, result("verify", "Confirmed".into(), false), resumed.clone()),
                (150, assistant("Backup exists", None, Vec::new()), resumed.clone()),
                (155, EntryKind::Event {
                    name: "run".into(),
                    data: json!({"run_id":"resumed", "status":"ok", "usage":{"input_tokens":50,"output_tokens":5}}),
                }, resumed),
            ]);
            let page = history_for_channel(
                &rows(entries),
                Some(DESKTOP_TAPE),
                &TaskDeliveries::default(),
                None,
                10,
            );
            let items = page["items"].as_array().unwrap();
            assert_eq!(items.len(), 2);
            assert_eq!(items[0]["text"], "Check the backup");
            assert_eq!(items[1]["text"], "Backup exists");
            assert_eq!(items[1]["trace"]["status"], "ok");
            assert_eq!(items[1]["trace"]["usage"]["input_tokens"], 50);
            let steps = items[1]["trace"]["steps"].as_array().unwrap();
            assert_eq!(steps.len(), if note { 2 } else { 3 });
            let verify = &steps[steps.len() - 2]["tools"][0];
            assert_eq!(verify["status"], "done");
            assert_eq!(verify["output"], "Confirmed");
        }
    }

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
            let page = history(&entries, None, 10);
            assert_eq!(page["items"][1]["text"], "The work is done");
            assert_eq!(page["items"][1]["tools"], expected);
            let trace = &page["items"][1]["trace"];
            if expected.is_null() {
                assert!(trace.is_null());
            } else {
                assert_eq!(trace["steps"][1]["compacted"], true);
                assert_eq!(
                    trace["steps"][0],
                    json!({"step":1,"status":"done","tools":[{
                        "call_id":"call","name":"work","status":"done","arguments":"{}","output":"Completed",
                    }]})
                );
                assert_eq!(trace.as_object().unwrap().len(), 2);
            }
        }
    }

    #[test]
    fn summarizes_foreground_tool_targets_on_one_line() {
        for (name, args, expected) in [
            ("shell", json!({"command":"  ls\n -l  "}), Some("ls -l")),
            (
                "file_read",
                json!({"path":"notes.md", "offset":7}),
                Some("notes.md:7"),
            ),
            (
                "file_write",
                json!({"path":"notes.md", "text":"body"}),
                Some("notes.md"),
            ),
            ("file_edit", json!({"path":"notes.md"}), Some("notes.md")),
            ("send_file", json!({"path":"notes.md"}), Some("notes.md")),
            ("memory_learn", json!({"topic":"Atlas"}), Some("Atlas")),
            (
                "memory",
                json!({"command":"view", "path":"MEMORY.md"}),
                Some("view MEMORY.md"),
            ),
            (
                "memory",
                json!({"command":"rename", "old_path":"a.md", "new_path":"b.md"}),
                Some("rename a.md → b.md"),
            ),
            (
                "memory_search",
                json!({"query":"备份  归档"}),
                Some("备份 归档"),
            ),
            (
                "memory_search",
                json!({"query":"deploy shell", "category":"procedures"}),
                Some("procedures · deploy shell"),
            ),
            (
                "memory_search",
                json!({"query":"deploy shell", "category":"all"}),
                Some("deploy shell"),
            ),
            (
                "transcript_search",
                json!({"query":" ", "conversation":"desktop"}),
                Some("desktop"),
            ),
            (
                "transcript_read",
                json!({"tape":"desktop~t9", "from":3, "char_offset":32}),
                Some("desktop #3 · 偏移 32"),
            ),
            (
                "codex",
                json!({"title":"检查脚本","cwd":"/repo","session":"s1"}),
                Some("检查脚本"),
            ),
            (
                "codex",
                json!({"cwd":"/repo","session":"s1"}),
                Some("/repo"),
            ),
            ("codex_sessions", json!({"session":"s1"}), Some("s1")),
            (
                "claude_code",
                json!({"title":"检查脚本", "cwd":"/project", "session":"s1"}),
                Some("检查脚本"),
            ),
            (
                "claude_code",
                json!({"title":" ", "session":"s1"}),
                Some("s1"),
            ),
            (
                "mcp_call",
                json!({"name":"wiki__search", "arguments":{"query":"备份"}}),
                Some("wiki/search · 备份"),
            ),
            (
                "mcp_call",
                json!({"server":"wiki", "tool":"search", "arguments":{"query":"line\nbreak", "id":"page"}}),
                Some("wiki/search · page"),
            ),
            (
                "mcp_read",
                json!({"server":"wiki", "uri":"file:///index"}),
                Some("file:///index"),
            ),
            (
                "mcp_read",
                json!({"uri":"file:///index"}),
                Some("file:///index"),
            ),
            (
                "mcp_read",
                json!({"server":"wiki", "uri":"  "}),
                Some("wiki"),
            ),
            ("mcp_search", json!({"server":"wiki"}), Some("wiki")),
            (
                "skill",
                json!({"name":"docs", "path":"references/api.md"}),
                Some("docs: references/api.md"),
            ),
            (
                "task_create",
                json!({"prompt":"核对\n备份", "delay_minutes":5}),
                Some("核对 备份"),
            ),
            ("task_create", json!({"delay_minutes":5}), Some("5 分钟后")),
            ("task_cancel", json!({"id":8}), Some("#8")),
            ("reply", json!({"text":"完成\n核对"}), Some("完成 核对")),
            ("lark_search", json!({"chat_name":"工程群"}), Some("工程群")),
            (
                "lark_pending",
                json!({"limit":5}),
                Some("待处理消息 · 最多 5 条"),
            ),
            (
                "lark_watch",
                json!({"chat_name":"工程群","sender_name":"小李","keyword":"发布"}),
                Some("工程群 · 小李 · 发布"),
            ),
            ("lark_watch", json!({"sender_id":"ou_1"}), Some("ou_1")),
            ("lark_watches", json!({}), Some("飞书监听")),
            (
                "lark_watches",
                json!({"limit":10}),
                Some("飞书监听 · 最多 10 条"),
            ),
            ("lark_unwatch", json!({"id":42}), Some("#42")),
            ("lark_show", json!({"message_id":"om_123"}), Some("om_123")),
            (
                "lark_mark_done",
                json!({"message_id":"om_123"}),
                Some("om_123"),
            ),
            (
                "lark_reply",
                json!({"message_id":"om_123", "text":"收到"}),
                Some("om_123"),
            ),
            (
                "lark_fetch_doc",
                json!({"url":"https://example.test/docx/a"}),
                Some("https://example.test/docx/a"),
            ),
            (
                "lookup",
                json!({"query":"a\nb", "path":"  ", "url":"target", "title":"other"}),
                Some("target"),
            ),
            ("backup_status", json!({"date":"today"}), None),
            ("lookup", json!({"text":"first\nsecond", "limit":1}), None),
            ("lookup", json!(["target"]), None),
        ] {
            assert_eq!(
                summarize_turn_tool(name, &args).as_deref(),
                expected,
                "{name}: {args}"
            );
        }
        let long = summarize_turn_tool("reply", &json!({"text":"档".repeat(121)})).unwrap();
        assert_eq!(long, format!("{}…", "档".repeat(119)));
    }

    #[test]
    fn builds_a_paginated_trace_with_notes_reasoning_tools_and_usage() {
        let meta = json!({"run_id":"current"});
        let entries = rows([
            (
                1_000,
                EntryKind::Message(Message::User("Check the backup".into())),
                meta.clone(),
            ),
            (
                1_380,
                assistant(
                    "Checking the archive",
                    Some(json!({"reasoning_content":"界".repeat(16_001)})),
                    vec![
                        call("success", json!({"query":"档".repeat(4_001)})),
                        call("failure", json!({})),
                    ],
                ),
                meta.clone(),
            ),
            (
                1_700,
                EntryKind::Event {
                    name: REPLY_EVENT.into(),
                    data: json!("Still working"),
                },
                Value::Null,
            ),
            (
                1_760,
                result("success", "好".repeat(8_001), false),
                meta.clone(),
            ),
            (
                1_800,
                result("failure", "read failed".into(), true),
                meta.clone(),
            ),
            (
                1_900,
                EntryKind::Anchor {
                    name: "compact".into(),
                    state: json!("private checkpoint"),
                },
                meta.clone(),
            ),
            (
                2_350,
                assistant(
                    "Backup checked",
                    Some(json!({"reasoning":"The archive is present"})),
                    vec![],
                ),
                meta.clone(),
            ),
            (
                2_400,
                EntryKind::Event {
                    name: "run".into(),
                    data: json!({
                        "run_id":"current","status":"ok","steps":2,"usage":{"input_tokens":1240,"output_tokens":185},
                    }),
                },
                meta,
            ),
        ]);
        let page = history(&entries, Some(8), 10);
        let items = page["items"].as_array().unwrap();
        assert_eq!(
            items
                .iter()
                .map(|item| item["id"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [1, 3, 7]
        );
        assert_eq!(items[1]["source"], "reply");
        assert_eq!(
            items[1]["tools"],
            json!([
                {"name":"tool_success","is_error":false}, {"name":"tool_failure","is_error":true},
            ])
        );
        let stage_trace = &items[1]["trace"];
        assert_eq!(stage_trace["started_at"], 1_000);
        assert_eq!(stage_trace["finished_at"], 1_800);
        assert_eq!(stage_trace["duration_ms"], 800);
        assert_eq!(stage_trace["status"], "ok");
        assert!(stage_trace.get("usage").is_none());
        let first = &stage_trace["steps"][0];
        assert_eq!(first["step"], 1);
        assert_eq!(first["status"], "done");
        assert_eq!(first["started_at"], 1_000);
        assert_eq!(first["finished_at"], 1_800);
        assert_eq!(first["duration_ms"], 800);
        assert_eq!(first["llm_duration_ms"], 380);
        assert_eq!(first["reasoning"].as_str().unwrap().chars().count(), 16_000);
        assert_eq!(first["note"], "Checking the archive");
        assert!(first.get("compacted").is_none());
        let success = &first["tools"][0];
        assert_eq!(success["status"], "done");
        assert_eq!(success["summary"], format!("{}…", "档".repeat(119)));
        assert!(success.get("is_error").is_none());
        assert_eq!(success["started_at"], 1_380);
        assert_eq!(success["finished_at"], 1_760);
        assert_eq!(success["duration_ms"], 380);
        for (value, flag, limit) in [
            ("arguments", "arguments_truncated", 4_000),
            ("output", "output_truncated", 8_000),
        ] {
            assert_eq!(success[flag], true);
            let excerpt = success[value].as_str().unwrap();
            assert_eq!(excerpt.chars().count(), limit);
            assert!(excerpt.ends_with('…'));
        }
        assert_eq!(
            first["tools"][1],
            json!({
                "call_id":"failure","name":"tool_failure","status":"error","is_error":true,"arguments":"{}","output":"read failed",
                "started_at":1_380,"finished_at":1_800,"duration_ms":420,
            })
        );
        assert!(items[2].get("tools").is_none());
        let trace = &items[2]["trace"];
        assert_eq!(trace["started_at"], 1_800);
        assert_eq!(trace["finished_at"], 2_400);
        assert_eq!(trace["duration_ms"], 600);
        assert_eq!(trace["status"], "ok");
        assert_eq!(
            trace["usage"],
            json!({"input_tokens":1240,"output_tokens":185})
        );
        assert_eq!(
            trace["steps"],
            json!([{
                "step":2,"status":"done","compacted":true,"reasoning":"The archive is present","tools":[],
                "started_at":1_900,"finished_at":2_350,"duration_ms":450,"llm_duration_ms":450,
            }])
        );
        assert_eq!(
            history(&entries, Some(7), 10)["items"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn segments_stage_replies_and_interjections_chronologically_across_pages() {
        let meta = json!({"run_id":"seg-run"});
        let interject_prefix = crate::app::INTERJECTION_FRAME;
        let entries = rows([
            (
                1_000,
                EntryKind::Message(Message::User("First request".into())),
                meta.clone(),
            ),
            (
                1_150,
                assistant(
                    "Checking two sources",
                    None,
                    vec![
                        call("reply_a", json!({"text":"First update"})),
                        call("reply_b", json!({"text":"Second update"})),
                        call("slow", json!({})),
                    ],
                ),
                meta.clone(),
            ),
            (
                1_200,
                EntryKind::Event {
                    name: REPLY_EVENT.into(),
                    data: json!("First update"),
                },
                meta.clone(),
            ),
            (
                1_210,
                EntryKind::Event {
                    name: REPLY_EVENT.into(),
                    data: json!("Second update"),
                },
                meta.clone(),
            ),
            (
                1_300,
                result("reply_a", "Sent.".into(), false),
                meta.clone(),
            ),
            (
                1_305,
                result("reply_b", "Sent.".into(), false),
                meta.clone(),
            ),
            (
                1_450,
                result("slow", "found data".into(), false),
                meta.clone(),
            ),
            (
                1_520,
                assistant(
                    "Running second check",
                    None,
                    vec![call("verify", json!({}))],
                ),
                meta.clone(),
            ),
            (
                1_680,
                result("verify", "verified".into(), false),
                meta.clone(),
            ),
            (
                1_720,
                EntryKind::Message(Message::User(format!(
                    "{interject_prefix}Also include yesterday"
                ))),
                meta.clone(),
            ),
            (
                1_900,
                assistant("All checks done", None, vec![]),
                meta.clone(),
            ),
            (
                1_910,
                EntryKind::Event {
                    name: "run".into(),
                    data: json!({"run_id":"seg-run","status":"ok","usage":{"input_tokens":300,"output_tokens":45}}),
                },
                meta,
            ),
        ]);
        let full = history_for_channel(
            &entries,
            Some(DESKTOP_TAPE),
            &TaskDeliveries::default(),
            None,
            20,
        );
        let items = full["items"].as_array().unwrap();
        assert_eq!(
            items
                .iter()
                .map(|item| (
                    item["id"].as_u64().unwrap(),
                    item["role"].as_str().unwrap(),
                    item["source"].as_str().unwrap_or(""),
                    item["text"].as_str().unwrap(),
                ))
                .collect::<Vec<_>>(),
            vec![
                (1, "owner", "", "First request"),
                (3, "cortana", "reply", "First update"),
                (4, "cortana", "reply", "Second update"),
                (8, "cortana", "progress", ""),
                (10, "owner", "", "Also include yesterday"),
                (11, "cortana", "", "All checks done"),
            ]
        );
        // Step 1 belongs to the first stage reply only; the second stage reply in the same step is not double-counted.
        assert_eq!(items[1]["trace"]["steps"][0]["step"], 1);
        assert_eq!(
            items[1]["trace"]["steps"][0]["tools"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(items[1]["trace"]["duration_ms"], 450);
        assert!(items[2].get("trace").is_none());
        assert!(items[2].get("tools").is_none());
        // Step 2 flushes as a standalone non-replyable progress item right before the interjection.
        assert_eq!(items[3]["replyable"], false);
        assert_eq!(items[3]["trace"]["steps"][0]["step"], 2);
        assert_eq!(
            items[3]["trace"]["steps"][0]["note"],
            "Running second check"
        );
        assert_eq!(items[3]["trace"]["duration_ms"], 230);
        assert!(reply_target(&entries, &TaskDeliveries::default(), &entries[7]).is_none());
        assert!(reply_target(&entries, &TaskDeliveries::default(), &entries[2]).is_some());
        // Interjection carries `interjected: true`, and Step 3 continues below it with continuous step numbering.
        assert_eq!(items[4]["interjected"], true);
        assert_eq!(items[5]["trace"]["steps"][0]["step"], 3);
        assert_eq!(items[5]["trace"]["started_at"], 1_720);
        assert_eq!(items[5]["trace"]["duration_ms"], 190);
        assert!(items[5].get("tools").is_none());

        // Paginate 2 items at a time with `before` and verify exact reconstruction without drops or duplicates.
        let mut collected = Vec::new();
        let mut cursor = None;
        loop {
            let page = history_for_channel(
                &entries,
                Some(DESKTOP_TAPE),
                &TaskDeliveries::default(),
                cursor,
                2,
            );
            let batch = page["items"].as_array().unwrap();
            assert!(!batch.is_empty());
            cursor = batch.first().and_then(|item| item["id"].as_u64());
            let mut next = batch.clone();
            next.extend(collected);
            collected = next;
            if page["more"] != true {
                break;
            }
        }
        assert_eq!(collected, *items);
    }

    #[test]
    fn keeps_last_visible_text_and_marks_unfinished_tools_and_run_errors() {
        let meta = json!({"run_id":"current"});
        let entries = rows([
            (
                100,
                EntryKind::Message(Message::User("Start work".into())),
                meta.clone(),
            ),
            (
                130,
                assistant(
                    "I can start",
                    None,
                    vec![call("pending", json!({"scope":"backup"}))],
                ),
                meta.clone(),
            ),
            (
                190,
                EntryKind::Event {
                    name: "run".into(),
                    data: json!({
                        "status":"error", "error":"maximum steps exceeded", "usage":{"input_tokens":0,"output_tokens":0},
                    }),
                },
                meta,
            ),
        ]);
        let partial = history(&entries[..2], None, 10);
        let item = &partial["items"][1];
        assert_eq!(item["text"], "I can start");
        assert_eq!(
            item["tools"],
            json!([{"name":"tool_pending","is_error":true}])
        );
        assert_eq!(item["trace"]["status"], "interrupted");
        let page = history(&entries, None, 10);
        assert_eq!(
            page["items"][1]["tools"],
            json!([{"name":"tool_pending","is_error":true}])
        );
        let trace = &page["items"][1]["trace"];
        assert_eq!(trace["status"], "error");
        assert!(trace.get("usage").is_none());
        assert_eq!(trace["duration_ms"], 90);
        assert_eq!(
            trace["steps"][0],
            json!({
                "step":1,"status":"error","error":"maximum steps exceeded",
                "started_at":100,"finished_at":190,"duration_ms":90,"llm_duration_ms":30,
                "tools":[{"call_id":"pending","name":"tool_pending","status":"interrupted","is_error":true,
                    "arguments":"{\"scope\":\"backup\"}","started_at":130}],
            })
        );
    }

    #[test]
    fn preserves_pre_run_compaction_before_user_entry() {
        let meta = json!({"run_id":"precompact"});
        let entries = rows([
            (
                900,
                EntryKind::Anchor {
                    name: "compact".into(),
                    state: json!("earlier context"),
                },
                meta.clone(),
            ),
            (
                1_000,
                EntryKind::Message(Message::User("Continue".into())),
                meta.clone(),
            ),
            (1_250, assistant("Continued", None, vec![]), meta),
        ]);
        let page = history(&entries, None, 10);
        let trace = &page["items"][1]["trace"];
        assert_eq!(trace["steps"][0]["compacted"], true);
        assert_eq!(trace["steps"][0]["duration_ms"], 250);
    }

    #[test]
    fn preserves_pre_run_compaction_and_start_time_for_approval_follow_ups() {
        let meta = json!({"run_id":"approval-precompact"});
        let approval_meta = json!({"run_id":"approval-precompact", "source":"approval"});
        let entries = rows([
            (
                900,
                EntryKind::Anchor {
                    name: "compact".into(),
                    state: json!("earlier context"),
                },
                meta.clone(),
            ),
            (
                1_000,
                EntryKind::Message(Message::User("[Approval update: r1-1]".into())),
                approval_meta,
            ),
            (
                1_250,
                assistant("Approved command finished", None, vec![]),
                meta,
            ),
        ]);
        let page = history(&entries, None, 10);
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["role"], "cortana");
        let trace = &items[0]["trace"];
        assert_eq!(trace["started_at"], 1_000);
        assert_eq!(trace["duration_ms"], 250);
        assert_eq!(trace["steps"][0]["compacted"], true);
        assert_eq!(trace["steps"][0]["duration_ms"], 250);
    }

    #[test]
    fn omits_traces_for_plain_replies_and_task_messages() {
        let entries = rows([
            (
                0,
                EntryKind::Message(Message::User("Hi".into())),
                Value::Null,
            ),
            (0, assistant("Hello", None, vec![]), Value::Null),
            (
                0,
                assistant(
                    "[Task #1] Task result",
                    Some(json!({"reasoning":"private"})),
                    vec![],
                ),
                Value::Null,
            ),
        ]);
        let page = history(&entries, None, 10);
        assert_eq!(
            page["items"],
            json!([
                {"id":1,"at":0,"role":"owner","text":"Hi"},
                {"id":2,"at":0,"role":"cortana","text":"Hello"},
                {"id":3,"at":0,"role":"cortana","text":"[Task #1] Task result","source":"task","task":1},
            ])
        );
    }

    #[test]
    fn task_trace_handles_repeats_resumes_legacy_ambiguity_and_step1_errors() {
        let call = |id: &str, name: &str, arguments: Value| ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
        };
        let tool_ok = |id: &str, name: &str, content: &str| {
            EntryKind::Message(Message::Tool(ToolResult {
                call_id: id.into(),
                name: name.into(),
                content: content.into(),
                is_error: false,
                images: Vec::new(),
            }))
        };
        let entries = vec![
            // Occurrence 1 (completed, reply id = 7)
            TapeEntry {
                id: 1,
                at: 100,
                kind: EntryKind::Anchor {
                    name: "task".into(),
                    state: Value::Null,
                },
                meta: json!({"scheduled_at": 100}),
            },
            TapeEntry {
                id: 2,
                at: 105,
                kind: EntryKind::Message(Message::User("Run check".into())),
                meta: json!({"run_id": "r1"}),
            },
            TapeEntry {
                id: 3,
                at: 120,
                kind: assistant(
                    "Secret note synth_note_999",
                    Some(json!({"reasoning": "Private thought synth_reason_888"})),
                    vec![call(
                        "c1",
                        "shell",
                        json!({"command": "PASSWORD=\"synth part1 part2\" cargo test -- --nocapture"}),
                    )],
                ),
                meta: json!({"run_id": "r1"}),
            },
            TapeEntry {
                id: 4,
                at: 150,
                kind: tool_ok("c1", "shell", "SECRET_OUTPUT=synth_out_777"),
                meta: json!({"run_id": "r1"}),
            },
            TapeEntry {
                id: 5,
                at: 170,
                kind: assistant("Done 1", None, vec![]),
                meta: json!({"run_id": "r1"}),
            },
            TapeEntry {
                id: 6,
                at: 175,
                kind: EntryKind::Event {
                    name: "run".into(),
                    data: json!({"run_id": "r1", "status": "ok", "usage": {"input_tokens": 10, "output_tokens": 5}}),
                },
                meta: json!({"run_id": "r1"}),
            },
            TapeEntry {
                id: 7,
                at: 180,
                kind: EntryKind::Event {
                    name: "task_reply".into(),
                    data: json!("[Task #1] Done 1"),
                },
                meta: Value::Null,
            },
            // Occurrence 2 (interrupted in r2, resumed in r3, reply id = 14)
            TapeEntry {
                id: 8,
                at: 200,
                kind: EntryKind::Anchor {
                    name: "task".into(),
                    state: Value::Null,
                },
                meta: json!({"scheduled_at": 200}),
            },
            TapeEntry {
                id: 9,
                at: 205,
                kind: EntryKind::Message(Message::User("Run check 2".into())),
                meta: json!({"run_id": "r2"}),
            },
            TapeEntry {
                id: 10,
                at: 220,
                kind: assistant(
                    "Starting",
                    None,
                    vec![call(
                        "c2",
                        "shell",
                        json!({"command": "curl -u synth_user:synth_pass_999 https://example.test"}),
                    )],
                ),
                meta: json!({"run_id": "r2"}),
            },
            // Crash before tool result or run event; resumed as r3 under same Anchor("task")
            TapeEntry {
                id: 11,
                at: 300,
                kind: EntryKind::Message(Message::User("Resume note".into())),
                meta: json!({"run_id": "r3"}),
            },
            TapeEntry {
                id: 12,
                at: 330,
                kind: assistant("Recovered", None, vec![]),
                meta: json!({"run_id": "r3"}),
            },
            TapeEntry {
                id: 13,
                at: 340,
                kind: EntryKind::Event {
                    name: "run".into(),
                    data: json!({"run_id": "r3", "status": "ok", "usage": {"input_tokens": 20, "output_tokens": 8}}),
                },
                meta: json!({"run_id": "r3"}),
            },
            TapeEntry {
                id: 14,
                at: 345,
                kind: EntryKind::Event {
                    name: "task_reply".into(),
                    data: json!("[Task #1] Recovered"),
                },
                meta: Value::Null,
            },
        ];

        // Exact selection of occurrence 1 by reply_id = 7, with allowlist-only minimal disclosure
        let first = task_trace(&entries, Some(7), false);
        assert_eq!(first["trace"]["status"], "ok");
        assert_eq!(first["trace"]["reply_id"], 7);
        assert_eq!(first["trace"]["steps"].as_array().unwrap().len(), 2);
        assert!(first["trace"].get("resumed").is_none());
        let step1 = &first["trace"]["steps"][0];
        assert!(step1.get("reasoning").is_none());
        assert!(step1.get("note").is_none());
        assert_eq!(step1["tools"][0]["summary"], "cargo test");
        assert!(step1["tools"][0].get("arguments").is_none());
        assert!(step1["tools"][0].get("output").is_none());
        let first_json = first.to_string();
        for forbidden in [
            "synth_note_999",
            "synth_reason_888",
            "synth_out_777",
            "part1",
            "PASSWORD",
        ] {
            assert!(
                !first_json.contains(forbidden),
                "task_trace leaked `{forbidden}` in {first_json}"
            );
        }

        // Latest occurrence (occurrence 2) stitches r2 + r3 sequentially and marks resumed: true
        let latest = task_trace(&entries, None, false);
        assert_eq!(latest["trace"]["status"], "ok");
        assert_eq!(latest["trace"]["resumed"], true);
        assert_eq!(latest["trace"]["reply_id"], 14);
        let steps = latest["trace"]["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0]["step"], 1);
        assert_eq!(steps[0]["status"], "interrupted");
        assert_eq!(steps[0]["tools"][0]["status"], "interrupted");
        assert_eq!(steps[0]["tools"][0]["summary"], "curl");
        assert!(!latest.to_string().contains("synth_pass_999"));
        assert_eq!(steps[1]["step"], 2);
        assert_eq!(steps[1]["status"], "done");

        // Legacy ambiguity protection: only_if_single returns ambiguous marker when >1 occurrences exist
        let ambiguous = task_trace(&entries, None, true);
        assert_eq!(
            ambiguous["trace"],
            json!({"status": "ok", "ambiguous": true, "runs": 2, "steps": []})
        );
        assert_eq!(
            task_trace(&entries[..7], None, true)["trace"]["reply_id"],
            7
        );

        // Step-1 error without assistant message synthesizes an error step honestly
        let failed = vec![
            TapeEntry {
                id: 1,
                at: 500,
                kind: EntryKind::Anchor {
                    name: "task".into(),
                    state: Value::Null,
                },
                meta: json!({"scheduled_at": 500}),
            },
            TapeEntry {
                id: 2,
                at: 505,
                kind: EntryKind::Message(Message::User("Fail".into())),
                meta: json!({"run_id": "r_err"}),
            },
            TapeEntry {
                id: 3,
                at: 530,
                kind: EntryKind::Event {
                    name: "run".into(),
                    data: json!({"run_id": "r_err", "status": "error", "error": "upstream timeout"}),
                },
                meta: json!({"run_id": "r_err"}),
            },
        ];
        let err_trace = task_trace(&failed, None, false);
        assert_eq!(err_trace["trace"]["status"], "error");
        assert_eq!(err_trace["trace"]["steps"][0]["status"], "error");
        assert_eq!(err_trace["trace"]["steps"][0]["error"], "请求超时");

        // Subsequent model error after a completed tool step must not mark the finished tool step failed
        // and must never echo raw upstream secrets from the error body.
        let post_tool_err = vec![
            TapeEntry {
                id: 1,
                at: 600,
                kind: EntryKind::Anchor {
                    name: "task".into(),
                    state: Value::Null,
                },
                meta: json!({"scheduled_at": 600}),
            },
            TapeEntry {
                id: 2,
                at: 605,
                kind: EntryKind::Message(Message::User("Check".into())),
                meta: json!({"run_id": "r_post"}),
            },
            TapeEntry {
                id: 3,
                at: 620,
                kind: assistant(
                    "",
                    None,
                    vec![call("c_ok", "file_read", json!({"path": "/tmp/a.txt"}))],
                ),
                meta: json!({"run_id": "r_post"}),
            },
            TapeEntry {
                id: 4,
                at: 660,
                kind: tool_ok("c_ok", "file_read", "ok"),
                meta: json!({"run_id": "r_post"}),
            },
            TapeEntry {
                id: 5,
                at: 710,
                kind: EntryKind::Event {
                    name: "run".into(),
                    data: json!({"run_id": "r_post", "status": "error", "error": "OpenAI HTTP 429 rate limited: {\"api_key\":\"sk-synth123456\"}"}),
                },
                meta: json!({"run_id": "r_post"}),
            },
        ];
        let split = task_trace(&post_tool_err, None, false);
        assert_eq!(split["trace"]["status"], "error");
        let split_steps = split["trace"]["steps"].as_array().unwrap();
        assert_eq!(split_steps.len(), 2);
        assert_eq!(split_steps[0]["status"], "done");
        assert_eq!(split_steps[0]["finished_at"], 660);
        assert!(split_steps[0].get("error").is_none());
        assert_eq!(split_steps[1]["status"], "error");
        assert_eq!(split_steps[1]["started_at"], 660);
        assert_eq!(split_steps[1]["finished_at"], 710);
        assert_eq!(split_steps[1]["error"], "接口请求过于频繁（HTTP 429）");
        assert!(!split.to_string().contains("sk-synth123456"));

        // Subsequent model-step interruption after a completed tool step keeps step 1 "done"
        // and records a separate "interrupted" step 2.
        let post_tool_int = vec![
            TapeEntry {
                id: 1,
                at: 600,
                kind: EntryKind::Anchor {
                    name: "task".into(),
                    state: Value::Null,
                },
                meta: json!({"scheduled_at": 600}),
            },
            TapeEntry {
                id: 2,
                at: 605,
                kind: EntryKind::Message(Message::User("Check".into())),
                meta: json!({"run_id": "r_int"}),
            },
            TapeEntry {
                id: 3,
                at: 620,
                kind: assistant(
                    "",
                    None,
                    vec![call(
                        "c_ok",
                        "shell",
                        json!({"command": "echo sk-synth1234567890"}),
                    )],
                ),
                meta: json!({"run_id": "r_int"}),
            },
            TapeEntry {
                id: 4,
                at: 660,
                kind: tool_ok("c_ok", "shell", "ok"),
                meta: json!({"run_id": "r_int"}),
            },
            TapeEntry {
                id: 5,
                at: 715,
                kind: EntryKind::Event {
                    name: "run".into(),
                    data: json!({"run_id": "r_int", "status": "interrupted"}),
                },
                meta: json!({"run_id": "r_int"}),
            },
        ];
        let split_int = task_trace(&post_tool_int, None, false);
        assert_eq!(split_int["trace"]["status"], "interrupted");
        assert!(!split_int.to_string().contains("sk-synth1234567890"));
        let int_steps = split_int["trace"]["steps"].as_array().unwrap();
        assert_eq!(int_steps.len(), 2);
        assert_eq!(int_steps[0]["status"], "done");
        assert_eq!(int_steps[0]["finished_at"], 660);
        assert_eq!(int_steps[0]["tools"][0]["summary"], "echo");
        assert_eq!(int_steps[1]["status"], "interrupted");
        assert_eq!(int_steps[1]["started_at"], 660);
        assert_eq!(int_steps[1]["finished_at"], 715);

        // Switching to a new run_id resets prior run's terminal status so an interrupted follow-up
        // run is not misreported as ok.
        let resumed_interrupted = vec![
            TapeEntry {
                id: 1,
                at: 800,
                kind: EntryKind::Anchor {
                    name: "task".into(),
                    state: Value::Null,
                },
                meta: json!({"scheduled_at": 800}),
            },
            TapeEntry {
                id: 2,
                at: 805,
                kind: EntryKind::Message(Message::User("Part 1".into())),
                meta: json!({"run_id": "r_first"}),
            },
            TapeEntry {
                id: 3,
                at: 820,
                kind: assistant("Part 1 done", None, vec![]),
                meta: json!({"run_id": "r_first"}),
            },
            TapeEntry {
                id: 4,
                at: 825,
                kind: EntryKind::Event {
                    name: "run".into(),
                    data: json!({"run_id": "r_first", "status": "ok"}),
                },
                meta: json!({"run_id": "r_first"}),
            },
            TapeEntry {
                id: 5,
                at: 900,
                kind: EntryKind::Message(Message::User("Part 2".into())),
                meta: json!({"run_id": "r_second"}),
            },
            TapeEntry {
                id: 6,
                at: 920,
                kind: assistant(
                    "",
                    None,
                    vec![call("c_hang", "shell", json!({"command": "cargo build"}))],
                ),
                meta: json!({"run_id": "r_second"}),
            },
        ];
        let int_trace = task_trace(&resumed_interrupted, None, false);
        assert_eq!(int_trace["trace"]["status"], "interrupted");
        assert_eq!(int_trace["trace"]["resumed"], true);
    }

    #[test]
    fn history_attributes_interleaved_and_resumed_replies_by_id_across_pages_without_topic_leaks() {
        let mut tape_ids: HashMap<&str, u64> = HashMap::new();
        let mut push_seq = 0_u64;
        let mut entry = |tape: &'static str, at: u64, kind: EntryKind, meta: Value| {
            push_seq += 1;
            let local_id = tape_ids.entry(tape).and_modify(|id| *id += 1).or_insert(1);
            SequencedEntry {
                seq: push_seq,
                tape: tape.into(),
                entry: TapeEntry {
                    id: *local_id,
                    at,
                    kind,
                    meta,
                },
            }
        };

        let entries = vec![
            // seq 1: Topic 1 owner message ("检查状态")
            entry(
                "owner~t1",
                100,
                EntryKind::Message(Message::User("检查状态".into())),
                json!({"run_id": "r1", "channel": "desktop"}),
            ),
            // seq 2: Topic 2 owner message with IDENTICAL text ("检查状态")
            entry(
                "owner~t2",
                110,
                EntryKind::Message(Message::User("检查状态".into())),
                json!({"run_id": "r2", "channel": "desktop"}),
            ),
            // seq 3: Topic 2 finishes first (adjacent to seq 2 -> no in_reply_to)
            entry(
                "owner~t2",
                120,
                assistant("第二个请求已完成", None, Vec::new()),
                json!({"run_id": "r2", "channel": "desktop"}),
            ),
            // seq 4: Topic 1 emits a mid-turn reply (separated from seq 1 -> in_reply_to = 1)
            entry(
                "owner~t1",
                130,
                EntryKind::Event {
                    name: REPLY_EVENT.into(),
                    data: json!("第一个请求正在核对日志"),
                },
                json!({"run_id": "r1", "channel": "desktop"}),
            ),
            // seq 5: Background task delivers on Topic 1 (must NOT have in_reply_to, breaks adjacency)
            entry(
                "owner~t1",
                140,
                assistant("定时巡检通过", None, Vec::new()),
                json!({"source": "task", "task_id": 7, "channel": "desktop"}),
            ),
            // seq 6: Topic 1 interrupted then resumed via approval, finally replies (still -> seq 1)
            entry(
                "owner~t1",
                145,
                EntryKind::Event {
                    name: "run".into(),
                    data: json!({"run_id": "r1", "status": "interrupted"}),
                },
                json!({"run_id": "r1"}),
            ),
            // seq 7: Approval continuation note on Topic 1
            entry(
                "owner~t1",
                150,
                EntryKind::Message(Message::User("[Owner approval] allow".into())),
                json!({"run_id": "r1_cont", "source": "approval", "channel": "desktop"}),
            ),
            // seq 8: Topic 1 final reply after task & approval continuation (in_reply_to = 1)
            entry(
                "owner~t1",
                160,
                assistant("第一个请求全部完成", None, Vec::new()),
                json!({"run_id": "r1_cont", "channel": "desktop"}),
            ),
            // seq 9: Interrupted owner message on Topic 3 that never finishes, followed by task + telegram turn
            entry(
                "owner~t3",
                170,
                EntryKind::Message(Message::User("半途取消的请求".into())),
                json!({"run_id": "r3", "channel": "desktop"}),
            ),
            // seq 10: Interrupted run on Topic 3
            entry(
                "owner~t3",
                175,
                EntryKind::Event {
                    name: "run".into(),
                    data: json!({"run_id": "r3", "status": "interrupted"}),
                },
                json!({"run_id": "r3"}),
            ),
            // seq 11: Task message on Topic 3 must NOT attach to seq 9
            entry(
                "owner~t3",
                180,
                assistant("独立后台通知", None, Vec::new()),
                json!({"source": "task", "task_id": 8, "channel": "desktop"}),
            ),
            // seq 12: Cross-channel Telegram turn on Topic 3 clears Desktop current_owner
            entry(
                "owner~t3",
                185,
                EntryKind::Message(Message::User("Telegram input".into())),
                json!({"run_id": "r3_tg", "channel": "telegram:1"}),
            ),
            entry(
                "owner~t3",
                190,
                assistant("Telegram reply", None, Vec::new()),
                json!({"run_id": "r3_tg", "channel": "telegram:1"}),
            ),
        ];

        let full = history_for_channel(
            &entries,
            Some(DESKTOP_TAPE),
            &TaskDeliveries::default(),
            None,
            50,
        );
        let serialized = full.to_string();
        for hidden in [
            "~t",
            "\"topic\"",
            "\"topic_title\"",
            "\"run_id\"",
            "话题",
            "〔",
        ] {
            assert!(
                !serialized.contains(hidden),
                "leaked {hidden} in {serialized}"
            );
        }
        let items = full["items"].as_array().unwrap();
        let ids: Vec<_> = items
            .iter()
            .map(|item| item["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5, 8, 9, 11]);
        assert!(items[0].get("in_reply_to").is_none());
        assert!(items[1].get("in_reply_to").is_none());
        // seq 3 immediately follows its own owner message seq 2 -> omitted
        assert!(items[2].get("in_reply_to").is_none());
        // seq 4 is Topic 1's mid-turn reply after Topic 2 -> attributes to seq 1 (not identical-text seq 2!)
        assert_eq!(
            items[3]["in_reply_to"],
            json!({"id": 1, "role": "owner", "text": "检查状态"})
        );
        // seq 5 is a task -> never attributed to an owner message
        assert!(items[4].get("in_reply_to").is_none());
        // seq 8 is Topic 1's resumed final reply after task -> attributes to seq 1
        assert_eq!(
            items[5]["in_reply_to"],
            json!({"id": 1, "role": "owner", "text": "检查状态"})
        );
        // seq 11 is a task after interrupted seq 9 -> never attributed to seq 9
        assert!(items[7].get("in_reply_to").is_none());

        // Verify pagination invariance across every single-item and two-item page boundary!
        for page_size in [1_usize, 2, 3] {
            let mut cursor = None;
            let mut paged = Vec::new();
            loop {
                let page = history_for_channel(
                    &entries,
                    Some(DESKTOP_TAPE),
                    &TaskDeliveries::default(),
                    cursor,
                    page_size,
                );
                let chunk = page["items"].as_array().unwrap();
                if chunk.is_empty() {
                    break;
                }
                cursor = chunk[0]["id"].as_u64();
                let mut reversed = chunk.clone();
                reversed.reverse();
                paged.extend(reversed);
                if page["more"] != true {
                    break;
                }
            }
            paged.reverse();
            assert_eq!(
                &paged, items,
                "pagination mismatch for page_size={page_size}"
            );
        }
    }
}
