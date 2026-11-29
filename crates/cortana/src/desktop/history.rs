use std::collections::{HashMap, VecDeque};

use cortana_core::{AssistantMessage, EntryKind, Message, TapeEntry, ToolCall, ToolResult, Usage};
use cortana_store_sqlite::{SequencedEntry, conversation_reply_text};
use serde::Serialize;
use serde_json::{Value, json};

use super::{TRACE_ARGUMENT_CHARS, TRACE_OUTPUT_CHARS, trace_excerpt};
use crate::{
    app::strip_interjection_frame,
    attachments::{EVENT as ATTACHMENT_EVENT, public_items},
    hub::{MOVE_IGNORE_FRAME, task_reply_id},
    mcp_prompts::clip,
};

pub(crate) const REPLY_EVENT: &str = "desktop_reply";

#[derive(Serialize)]
struct Tool<'a> {
    name: &'a str,
    is_error: bool,
}

#[derive(Default, Serialize)]
struct Timing {
    #[serde(skip_serializing_if = "Option::is_none")]
    started_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    finished_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
}

impl Timing {
    fn between(start: u64, end: u64) -> Self {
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
            step: self.steps.len() + 1,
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

    fn take_trace(&mut self, following: Following<'a>, has_tools: bool) -> Option<TurnTrace<'a>> {
        let steps = std::mem::take(&mut self.steps);
        let last = steps.last()?;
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
                step.compacted
                    || !step.reasoning.is_empty()
                    || !step.note.is_empty()
                    || !step.tools.is_empty()
                    || step.error.is_some()
            });
        visible.then(|| TurnTrace {
            status,
            timing: Timing::between(self.started_at, end),
            usage,
            steps,
        })
    }
}

pub(super) fn history(entries: &[SequencedEntry], before: Option<u64>, limit: usize) -> Value {
    let mut tapes: HashMap<_, Vec<_>> = HashMap::new();
    for entry in entries {
        tapes.entry(entry.tape.as_str()).or_default().push(entry);
    }
    let mut items = Vec::new();
    for entries in tapes.values() {
        items.extend(tape_history(entries, before, limit));
    }
    items.sort_unstable_by_key(|(seq, _)| *seq);
    let more = items.len() > limit;
    let skip = items.len().saturating_sub(limit);
    let items: Vec<_> = items.into_iter().skip(skip).map(|(_, item)| item).collect();
    json!({"items": items, "more": more})
}

fn tape_history(
    entries: &[&SequencedEntry],
    before: Option<u64>,
    limit: usize,
) -> VecDeque<(u64, Value)> {
    let mut items = VecDeque::new();
    let mut progress = Progress::default();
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
        {
            progress = Progress {
                run: Some(id),
                ..Default::default()
            };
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
        let visible = match &entry.kind {
            EntryKind::Message(Message::User(text)) if text == MOVE_IGNORE_FRAME => None,
            EntryKind::Message(Message::User(_))
                if entry.meta["source"] == crate::approvals::SOURCE =>
            {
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
                let text = if let Some(text) = strip_interjection_frame(text) {
                    progress.next_step_at = entry.at;
                    text
                } else {
                    progress = Progress {
                        run: entry_run,
                        started_at: entry.at,
                        next_step_at: entry.at,
                        compacted: same_run && progress.compacted,
                        ..Default::default()
                    };
                    text
                };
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
                Some(visible)
            }
            EntryKind::Message(Message::Assistant(message)) if is_task(entry, message) => {
                (!message.content.trim().is_empty()).then(|| {
                    let mut visible = item("cortana", &message.content);
                    visible["source"] = json!("task");
                    visible
                })
            }
            EntryKind::Message(Message::Assistant(message)) => {
                // The page cursor applies to visible messages, not their supporting records.
                let tail = &entries[index + 1..];
                let following = after_step(tail, progress.run);
                let has_tools = !message.tool_calls.is_empty();
                let results = if has_tools {
                    batch_results(tail, progress.run)
                } else {
                    HashMap::new()
                };
                progress.record_step(entry.at, message, &results, following);
                let terminal = !message.content.trim().is_empty()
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
                let visible = terminal.then(|| {
                    let mut visible = assistant(&message.content, &progress.tools);
                    if let Some(trace) = progress.take_trace(following, has_tools) {
                        visible["trace"] = json!(trace);
                    }
                    visible
                });
                if !has_tools || terminal {
                    progress.tools.clear();
                    progress.steps.clear();
                }
                visible
            }
            EntryKind::Event { name, data } if name == REPLY_EVENT => data.as_str().map(|text| {
                let mut visible = item("cortana", &conversation_reply_text(text));
                visible["source"] = json!("reply");
                visible
            }),
            EntryKind::Event { name, .. } if name == "run" => {
                progress = Progress::default();
                None
            }
            EntryKind::Anchor { name, .. } if name == "compact" && entry_run.is_some() => {
                progress.compacted = true;
                progress.next_step_at = entry.at;
                None
            }
            EntryKind::Anchor { .. } if !same_run => {
                progress = Progress::default();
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

fn is_task(entry: &TapeEntry, message: &AssistantMessage) -> bool {
    entry.meta["source"] == "task"
        || (entry.meta.is_null() && task_reply_id(&message.content).is_some())
}

fn after_step<'a>(entries: &[&'a SequencedEntry], run: Option<&str>) -> Following<'a> {
    for row in entries {
        let entry = &row.entry;
        if entry.meta["source"] == "retopic" {
            continue;
        }
        let entry_run = entry.meta["run_id"].as_str();
        if entry_run.is_some() && entry_run != run {
            break;
        }
        match &entry.kind {
            EntryKind::Message(Message::Assistant(message)) if !is_task(entry, message) => {
                return Following::Step;
            }
            EntryKind::Message(Message::User(text))
                if entry.meta["source"] != crate::approvals::SOURCE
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
        assert!(items[1].get("tools").is_none());
        assert!(items[1].get("trace").is_none());
        assert_eq!(
            items[2]["tools"],
            json!([
                {"name":"tool_success","is_error":false}, {"name":"tool_failure","is_error":true},
            ])
        );
        let trace = &items[2]["trace"];
        assert_eq!(trace["started_at"], 1_000);
        assert_eq!(trace["finished_at"], 2_400);
        assert_eq!(trace["duration_ms"], 1_400);
        assert_eq!(trace["status"], "ok");
        assert_eq!(
            trace["usage"],
            json!({"input_tokens":1240,"output_tokens":185})
        );
        let first = &trace["steps"][0];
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
        assert_eq!(
            trace["steps"][1],
            json!({
                "step":2,"status":"done","compacted":true,"reasoning":"The archive is present","tools":[],
                "started_at":1_900,"finished_at":2_350,"duration_ms":450,"llm_duration_ms":450,
            })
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
                {"id":3,"at":0,"role":"cortana","text":"[Task #1] Task result","source":"task"},
            ])
        );
    }
}
