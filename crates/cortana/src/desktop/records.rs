//! Structured trajectory and transcript record projection for Desktop.
//!
//! Preserves 1-to-1 SQLite record sequence IDs and pagination counts while pairing assistant
//! tool-call batches with their tool results, stripping internal continuation/interjection prompt
//! frames without altering user body text, and redacting internal topic/run identifiers without
//! adding private model reasoning.

use std::collections::HashMap;

use cortana_core::{AssistantMessage, EntryKind, Message, TapeEntry, ToolCall, ToolResult};
use cortana_store_sqlite::{RecordWindow, SequencedEntry, TranscriptHit, conversation_reply_text};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{
    LEDGER_SUFFIX, TRACE_ARGUMENT_CHARS, TRACE_OUTPUT_CHARS,
    history::{REPLY_EVENT, Timing, internal_user, is_task, summarize_turn_tool},
    logical_tape, trace_excerpt,
};
use crate::{
    app::strip_interjection_frame, hub::task_reply_id, mcp_prompts::clip,
    pending_work::RESUME_SOURCE, reply_context::ReplyTo,
};

pub(super) const RECORD_LOOKAHEAD: usize = 24;
const RECORD_TEXT_CHARS: usize = 4_000;
const SEARCH_EXCERPT_LEAD: usize = 48;
const SEARCH_EXCERPT_CHARS: usize = 300;

#[derive(Serialize)]
struct RecordToolCall {
    call_id: String,
    name: String,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    result_id: Option<u64>,
}

type PairedToolResult<'a> = (&'a ToolResult, u64, u64);

#[derive(Clone, Copy)]
struct BatchToolResult<'a> {
    result: &'a ToolResult,
    at: u64,
    seq: u64,
    in_window: bool,
}

#[derive(Default)]
struct ProjectedBatch {
    calls: Vec<RecordToolCall>,
    duration_ms: Option<u64>,
}

struct SearchSegment {
    role: Option<&'static str>,
    name: Option<String>,
    section: &'static str,
    call_id: Option<String>,
    is_error: bool,
    haystack: String,
    display: String,
}

pub(super) fn project_window(window: RecordWindow) -> Value {
    let combined: Vec<&SequencedEntry> = window
        .entries
        .iter()
        .chain(window.lookahead.iter())
        .collect();
    let window_len = window.entries.len();

    let mut assistant_batches: HashMap<u64, ProjectedBatch> = HashMap::new();
    let mut paired_tools: HashMap<u64, u64> = HashMap::new();

    for (index, row) in window.entries.iter().enumerate() {
        let EntryKind::Message(Message::Assistant(message)) = &row.entry.kind else {
            continue;
        };
        if message.tool_calls.is_empty() {
            continue;
        }
        let run_id = row.entry.meta["run_id"].as_str();
        let (results, batch_ended) =
            collect_batch_results(&combined, index + 1, window_len, &row.tape, run_id);
        let is_single_call = message.tool_calls.len() == 1;
        let mut calls = Vec::with_capacity(message.tool_calls.len());
        let mut max_finished_at: Option<u64> = None;
        for call in &message.tool_calls {
            let paired = results.get(call.id.as_str()).copied();
            if let Some(hit) = paired {
                max_finished_at = Some(max_finished_at.map_or(hit.at, |prev| prev.max(hit.at)));
                if hit.in_window {
                    paired_tools.insert(hit.seq, row.seq);
                }
            }
            calls.push(build_tool_call(
                call,
                row.entry.at,
                paired.map(|hit| (hit.result, hit.at, hit.seq)),
                batch_ended,
                is_single_call,
            ));
        }
        let duration_ms = max_finished_at
            .and_then(|finished_at| Timing::between(row.entry.at, finished_at).duration_ms);
        assistant_batches.insert(row.seq, ProjectedBatch { calls, duration_ms });
    }

    let entries: Vec<Value> = window
        .entries
        .iter()
        .map(|row| {
            project_entry(
                row,
                assistant_batches.remove(&row.seq),
                paired_tools.get(&row.seq).copied(),
            )
        })
        .collect();

    json!({
        "entries": entries,
        "more_before": window.more_before,
        "more_after": window.more_after,
    })
}

pub(super) fn search_record_hits(row: SequencedEntry, terms: &[&str]) -> Vec<TranscriptHit> {
    let seq = row.seq;
    let at = row.entry.at;
    let tape = row.tape;
    let segments = build_search_segments(&row.entry.meta, &row.entry.kind);
    if segments.is_empty() {
        return Vec::new();
    }

    let mut direct_hits = Vec::new();
    for segment in &segments {
        if matches_all_terms(&segment.haystack, terms) {
            let excerpt = focused_excerpt(
                &segment.display,
                terms,
                SEARCH_EXCERPT_LEAD,
                SEARCH_EXCERPT_CHARS,
            );
            if !excerpt.is_empty() {
                direct_hits.push(TranscriptHit {
                    tape: tape.clone(),
                    id: seq,
                    at,
                    role: segment.role,
                    name: segment.name.clone(),
                    text: excerpt,
                    section: Some(segment.section),
                    call_id: segment.call_id.clone(),
                    is_error: segment.is_error,
                });
            }
        }
    }
    if !direct_hits.is_empty() || terms.len() <= 1 || segments.len() <= 1 {
        return direct_hits;
    }

    // Multi-word query spanning multiple segments of the same Assistant step: verify all terms
    // appear across sanitized segments, then emit one concise snippet from only matching segments.
    let combined_lower = segments
        .iter()
        .map(|segment| segment.haystack.to_lowercase())
        .collect::<Vec<_>>()
        .join("\n");
    if !terms.iter().all(|term| combined_lower.contains(term)) {
        return Vec::new();
    }
    let contributing: Vec<&SearchSegment> = segments
        .iter()
        .filter(|segment| matches_any_term(&segment.haystack, terms))
        .collect();
    if contributing.is_empty() {
        return Vec::new();
    }
    let tool_segments: Vec<&&SearchSegment> = contributing
        .iter()
        .filter(|segment| segment.section == "tool_call")
        .collect();
    let primary = if tool_segments.len() == 1 {
        *tool_segments[0]
    } else {
        contributing[0]
    };
    let text = contributing
        .iter()
        .take(2)
        .map(|segment| focused_excerpt(&segment.display, terms, 20, 72))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    if text.is_empty() {
        return Vec::new();
    }
    vec![TranscriptHit {
        tape,
        id: seq,
        at,
        role: primary.role,
        name: if tool_segments.len() == 1 {
            tool_segments[0].name.clone()
        } else {
            None
        },
        text,
        section: Some(if tool_segments.len() == 1 {
            "tool_call"
        } else {
            primary.section
        }),
        call_id: if tool_segments.len() == 1 {
            tool_segments[0].call_id.clone()
        } else {
            None
        },
        is_error: contributing.iter().any(|segment| segment.is_error),
    }]
}

fn project_entry(
    row: &SequencedEntry,
    batch: Option<ProjectedBatch>,
    paired_with: Option<u64>,
) -> Value {
    let entry = &row.entry;
    match &entry.kind {
        EntryKind::Message(Message::System(_)) => json!({
            "id": row.seq,
            "at": entry.at,
            "kind": "message",
            "role": Value::Null,
            "name": Value::Null,
            "text": "",
            "is_error": false,
        }),
        EntryKind::Message(Message::User(text)) => {
            let (body, interjected, source) = sanitize_user_message(&entry.meta, text);
            let mut item = json!({
                "id": row.seq,
                "at": entry.at,
                "kind": "message",
                "role": "user",
                "name": Value::Null,
                "text": clip(&body, RECORD_TEXT_CHARS),
                "is_error": false,
            });
            if interjected {
                item["interjected"] = json!(true);
            }
            if let Some(source) = source {
                item["source"] = json!(source);
            }
            if let Some(files) = entry.meta["display_attachments"].as_array()
                && !files.is_empty()
            {
                item["attachments"] = Value::Array(files.clone());
            }
            if let Some(value) = entry.meta.get("reply_to")
                && let Ok(reply) = ReplyTo::deserialize(value)
                && let Some(preview) = reply.desktop_preview()
            {
                item["reply_to"] = preview;
            }
            item
        }
        EntryKind::Message(Message::Assistant(message)) => {
            let first_name = message.tool_calls.first().map(|call| call.name.clone());
            let mut item = json!({
                "id": row.seq,
                "at": entry.at,
                "kind": "message",
                "role": "assistant",
                "name": first_name,
                "text": clip(&message.content, RECORD_TEXT_CHARS),
                "is_error": false,
            });
            if is_task(entry, message) {
                item["source"] = json!("task");
                if let Some(task_id) = entry.meta["task_id"]
                    .as_u64()
                    .or_else(|| task_reply_id(&message.content))
                {
                    item["task"] = json!(task_id);
                }
            }
            if let Some(batch) = batch
                && !batch.calls.is_empty()
            {
                let result_ids: Vec<u64> = batch
                    .calls
                    .iter()
                    .filter_map(|call| call.result_id)
                    .collect();
                if !result_ids.is_empty() {
                    item["result_ids"] = json!(result_ids);
                }
                if let Some(duration_ms) = batch.duration_ms {
                    item["duration_ms"] = json!(duration_ms);
                }
                item["calls"] = json!(batch.calls);
            }
            item
        }
        EntryKind::Message(Message::Tool(result)) => {
            let mut item = json!({
                "id": row.seq,
                "at": entry.at,
                "kind": "message",
                "role": "tool",
                "name": result.name,
                "text": clip(&sanitize_tool_text(&result.content), RECORD_TEXT_CHARS),
                "is_error": result.is_error,
                "call_id": result.call_id,
            });
            if let Some(assistant_id) = paired_with {
                item["paired_with"] = json!(assistant_id);
            }
            item
        }
        EntryKind::Anchor { name, state } => {
            let (clean_name, clean_text) = sanitize_anchor(name, state);
            json!({
                "id": row.seq,
                "at": entry.at,
                "kind": "anchor",
                "role": Value::Null,
                "name": clean_name,
                "text": clip(&clean_text, RECORD_TEXT_CHARS),
                "is_error": false,
            })
        }
        EntryKind::Event { name, data } => {
            let (clean_name, clean_text) = sanitize_event(name, data);
            json!({
                "id": row.seq,
                "at": entry.at,
                "kind": "event",
                "role": Value::Null,
                "name": clean_name,
                "text": clip(&clean_text, RECORD_TEXT_CHARS),
                "is_error": false,
            })
        }
    }
}

fn collect_batch_results<'a>(
    combined: &[&'a SequencedEntry],
    start: usize,
    window_len: usize,
    tape: &str,
    run_id: Option<&str>,
) -> (HashMap<&'a str, BatchToolResult<'a>>, bool) {
    let mut results = HashMap::new();
    let mut batch_ended = false;
    for (offset, row) in combined[start..].iter().enumerate() {
        if row.tape != tape {
            continue;
        }
        let entry = &row.entry;
        if entry.meta["source"] == "retopic" {
            continue;
        }
        if entry.meta["run_id"]
            .as_str()
            .is_some_and(|id| Some(id) != run_id)
        {
            batch_ended = true;
            break;
        }
        match &entry.kind {
            EntryKind::Message(Message::Tool(result)) => {
                let in_window = start + offset < window_len;
                results.insert(
                    result.call_id.as_str(),
                    BatchToolResult {
                        result,
                        at: entry.at,
                        seq: row.seq,
                        in_window,
                    },
                );
            }
            EntryKind::Event { name, .. } if name == "run" => {
                batch_ended = true;
                break;
            }
            EntryKind::Event { .. } => (),
            EntryKind::Message(Message::Assistant(message)) if is_task(entry, message) => (),
            _ => {
                batch_ended = true;
                break;
            }
        }
    }
    (results, batch_ended)
}

fn build_tool_call(
    call: &ToolCall,
    call_at: u64,
    paired: Option<PairedToolResult<'_>>,
    batch_ended: bool,
    is_single_call: bool,
) -> RecordToolCall {
    let clean_args = sanitize_json_value(&call.arguments, false);
    let rendered_args = format_arguments(&clean_args);
    let (arguments, arguments_truncated) = trace_excerpt(&rendered_args, TRACE_ARGUMENT_CHARS);
    let (output, output_truncated) = paired.map_or_else(Default::default, |(result, _, _)| {
        trace_excerpt(&sanitize_tool_text(&result.content), TRACE_OUTPUT_CHARS)
    });
    let status = match paired {
        Some((result, _, _)) if result.is_error => "error",
        Some(_) => "done",
        None if batch_ended => "interrupted",
        None => "running",
    };
    let is_error = paired.is_some_and(|(result, _, _)| result.is_error);
    let timing = match paired {
        Some((_, finished_at, _)) if is_single_call => Timing::between(call_at, finished_at),
        Some((_, finished_at, _)) => Timing {
            started_at: None,
            finished_at: Some(finished_at),
            duration_ms: None,
        },
        None => Timing::default(),
    };
    RecordToolCall {
        call_id: call.id.clone(),
        name: call.name.clone(),
        summary: summarize_turn_tool(&call.name, &clean_args),
        status,
        is_error,
        timing,
        arguments,
        arguments_truncated,
        output,
        output_truncated,
        result_id: paired.map(|(_, _, seq)| seq),
    }
}

fn format_arguments(value: &Value) -> String {
    match value {
        Value::Object(map) if map.is_empty() => "{}".into(),
        Value::Object(_) | Value::Array(_) => {
            serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
        }
        _ => value.to_string(),
    }
}

fn sanitize_user_message(meta: &Value, text: &str) -> (String, bool, Option<&'static str>) {
    if internal_user_source(meta) == Some(crate::approvals::SOURCE) {
        let note = meta["owner_note"]
            .as_str()
            .map(str::trim)
            .filter(|note| !note.is_empty());
        let rendered = match note {
            Some(note) => format!("审批补充：{note}"),
            None => "已确认审批".into(),
        };
        return (rendered, false, Some("approval"));
    }
    if internal_user_source(meta) == Some(RESUME_SOURCE) {
        return ("重启后继续中断的步骤".into(), false, Some("resume"));
    }
    let (raw_body, interjected) = match strip_interjection_frame(text) {
        Some(stripped) => (stripped, true),
        None => (text, false),
    };
    if let Some(display) = meta["display_text"].as_str() {
        let has_files = meta["display_attachments"]
            .as_array()
            .is_some_and(|files| !files.is_empty());
        if !display.trim().is_empty() || has_files {
            return (display.to_owned(), interjected, None);
        }
    }
    (raw_body.to_owned(), interjected, None)
}

fn internal_user_source(meta: &Value) -> Option<&str> {
    let dummy = TapeEntry {
        id: 0,
        at: 0,
        kind: EntryKind::Event {
            name: String::new(),
            data: Value::Null,
        },
        meta: meta.clone(),
    };
    internal_user(&dummy)
        .then(|| meta["source"].as_str())
        .flatten()
}

fn build_search_segments(meta: &Value, kind: &EntryKind) -> Vec<SearchSegment> {
    match kind {
        EntryKind::Message(Message::System(_)) => Vec::new(),
        EntryKind::Message(Message::User(text)) => {
            let (body, _, _) = sanitize_user_message(meta, text);
            let display = clean_markdown_text(&body);
            if display.is_empty() {
                return Vec::new();
            }
            vec![SearchSegment {
                role: Some("user"),
                name: None,
                section: "user",
                call_id: None,
                is_error: false,
                haystack: format!("{body}\n{display}"),
                display,
            }]
        }
        EntryKind::Message(Message::Assistant(message)) => build_assistant_segments(message),
        EntryKind::Message(Message::Tool(result)) => {
            let raw = sanitize_tool_text(&result.content);
            let clean = clean_tool_output_text(&raw);
            let display = if clean.is_empty() {
                result.name.clone()
            } else {
                clean
            };
            vec![SearchSegment {
                role: Some("tool"),
                name: Some(result.name.clone()),
                section: "tool_result",
                call_id: Some(result.call_id.clone()),
                is_error: result.is_error,
                haystack: format!("{}\n{raw}\n{display}", result.name),
                display,
            }]
        }
        EntryKind::Anchor { name, state } => {
            let (clean_name, clean_text) = sanitize_anchor(name, state);
            if clean_text.trim().is_empty() {
                return Vec::new();
            }
            let display = clean_tool_output_text(&clean_text);
            if display.is_empty() {
                return Vec::new();
            }
            vec![SearchSegment {
                role: None,
                name: Some(clean_name.clone()),
                section: "anchor",
                call_id: None,
                is_error: false,
                haystack: format!("{clean_name}\n{clean_text}\n{display}"),
                display,
            }]
        }
        EntryKind::Event { name, data } => {
            let (clean_name, clean_text) = sanitize_event(name, data);
            let display = clean_tool_output_text(&clean_text);
            let shown = if display.is_empty() {
                clean_name.clone()
            } else {
                display
            };
            vec![SearchSegment {
                role: None,
                name: Some(clean_name.clone()),
                section: "event",
                call_id: None,
                is_error: false,
                haystack: format!("{clean_name}\n{clean_text}\n{shown}"),
                display: shown,
            }]
        }
    }
}

fn build_assistant_segments(message: &AssistantMessage) -> Vec<SearchSegment> {
    let mut segments = Vec::with_capacity(1 + message.tool_calls.len());
    if !message.content.trim().is_empty() {
        let display = clean_markdown_text(&message.content);
        if !display.is_empty() {
            segments.push(SearchSegment {
                role: Some("assistant"),
                name: None,
                section: "reply",
                call_id: None,
                is_error: false,
                haystack: format!("{}\n{display}", message.content),
                display,
            });
        }
    }
    for call in &message.tool_calls {
        let clean_args = sanitize_json_value(&call.arguments, false);
        let summary = summarize_turn_tool(&call.name, &clean_args);
        let args_preview = clean_json_text(&clean_args);
        let display = if !args_preview.is_empty() {
            args_preview.clone()
        } else {
            summary.clone().unwrap_or_else(|| call.name.clone())
        };
        let mut haystack = call.name.clone();
        if let Some(summary) = &summary {
            haystack.push('\n');
            haystack.push_str(summary);
        }
        if !args_preview.is_empty() {
            haystack.push('\n');
            haystack.push_str(&args_preview);
        }
        if clean_args != json!({}) && !clean_args.is_null() {
            haystack.push('\n');
            haystack.push_str(&clean_args.to_string());
        }
        segments.push(SearchSegment {
            role: Some("assistant"),
            name: Some(call.name.clone()),
            section: "tool_call",
            call_id: Some(call.id.clone()),
            is_error: false,
            haystack,
            display,
        });
    }
    segments
}

fn matches_all_terms(haystack: &str, terms: &[&str]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let lower = haystack.to_lowercase();
    terms.iter().all(|term| lower.contains(term))
}

fn matches_any_term(haystack: &str, terms: &[&str]) -> bool {
    if terms.is_empty() {
        return true;
    }
    let lower = haystack.to_lowercase();
    terms.iter().any(|term| lower.contains(term))
}

fn clean_markdown_text(text: &str) -> String {
    let mut parts = Vec::new();
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("```")
            || trimmed.starts_with("~~~")
            || is_markdown_table_rule(trimmed)
        {
            continue;
        }
        let stripped = strip_line_markdown_prefix(trimmed);
        let line = if stripped.starts_with('|') || stripped.ends_with('|') {
            stripped
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .collect::<Vec<_>>()
                .join(" · ")
        } else {
            stripped.to_owned()
        };
        let inline_cleaned = strip_inline_markdown(&line);
        if !inline_cleaned.is_empty() {
            parts.push(inline_cleaned);
        }
    }
    collapse_spaces(&parts.join(" "))
}

fn is_markdown_table_rule(line: &str) -> bool {
    line.contains('|')
        && line.contains('-')
        && line
            .chars()
            .all(|ch| matches!(ch, '|' | '-' | ':' | ' ' | '\t'))
}

fn strip_line_markdown_prefix(mut line: &str) -> &str {
    while let Some(rest) = line.strip_prefix('>') {
        line = rest.trim_start();
    }
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes)
        && let Some(rest) = line[hashes..].strip_prefix(' ')
    {
        return rest.trim_start();
    }
    for bullet in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(bullet) {
            return rest.trim_start();
        }
    }
    line
}

fn strip_inline_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    'outer: while !rest.is_empty() {
        if let Some(after_bang) = rest.strip_prefix("![")
            && let Some((alt, tail)) = split_markdown_link(after_bang)
        {
            out.push_str(alt);
            rest = tail;
            continue;
        }
        if let Some(after_bracket) = rest.strip_prefix('[')
            && let Some((label, tail)) = split_markdown_link(after_bracket)
        {
            out.push_str(label);
            rest = tail;
            continue;
        }
        for marker in ["**", "__", "~~"] {
            if let Some(tail) = rest.strip_prefix(marker) {
                rest = tail;
                continue 'outer;
            }
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        if ch != '`' {
            out.push(ch);
        }
        rest = &rest[ch.len_utf8()..];
    }
    collapse_spaces(&out)
}

fn split_markdown_link(after_open_bracket: &str) -> Option<(&str, &str)> {
    let close_bracket = after_open_bracket.find("](")?;
    let label = &after_open_bracket[..close_bracket];
    if label.contains('[') || label.contains('\n') {
        return None;
    }
    let after_paren = &after_open_bracket[close_bracket + 2..];
    let close_paren = after_paren.find(')')?;
    Some((label, &after_paren[close_paren + 1..]))
}

fn clean_json_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => collapse_spaces(s),
        Value::Array(items) => items
            .iter()
            .map(clean_json_text)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(", "),
        Value::Object(map) => map
            .iter()
            .filter_map(|(key, val)| {
                let rendered = clean_json_text(val);
                (!rendered.is_empty()).then(|| format!("{key}: {rendered}"))
            })
            .collect::<Vec<_>>()
            .join(" · "),
    }
}

fn clean_tool_output_text(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
    {
        let cleaned = clean_json_text(&sanitize_json_value(&parsed, false));
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    trimmed
        .lines()
        .map(collapse_spaces)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

fn collapse_spaces(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn focused_excerpt(text: &str, terms: &[&str], lead_chars: usize, max_chars: usize) -> String {
    let clean = collapse_spaces(text);
    if clean.is_empty() {
        return String::new();
    }
    let total_chars = clean.chars().count();
    if total_chars <= max_chars {
        return clean;
    }
    let start_char = if terms.is_empty() {
        0
    } else {
        let lower = clean.to_lowercase();
        let earliest = terms
            .iter()
            .filter_map(|term| lower.find(term))
            .min()
            .unwrap_or(0);
        let mut before = lower[..earliest].chars().count();
        let mut original = 0_usize;
        for ch in clean.chars() {
            let Some(remaining) = before.checked_sub(ch.to_lowercase().count()) else {
                break;
            };
            before = remaining;
            original += 1;
        }
        original.saturating_sub(lead_chars)
    };
    let start_byte = clean
        .char_indices()
        .nth(start_char)
        .map_or(0, |(byte, _)| byte);
    let mut out = if start_char > 0 {
        format!("…{}", &clean[start_byte..])
    } else {
        clean[start_byte..].to_owned()
    };
    if let Some((end_byte, _)) = out.char_indices().nth(max_chars)
        && let Some((last_byte, _)) = out[..end_byte].char_indices().next_back()
    {
        out.truncate(last_byte);
        out.push('…');
    }
    out
}

fn sanitize_anchor(name: &str, state: &Value) -> (String, String) {
    if name == "topic" || name.contains("topic") {
        return ("context".into(), String::new());
    }
    if name == "compact" {
        return ("compact".into(), String::new());
    }
    if name == "task" {
        return ("task".into(), String::new());
    }
    (
        name.to_owned(),
        sanitize_json_value(state, true).to_string(),
    )
}

fn sanitize_event(name: &str, data: &Value) -> (String, String) {
    if name == REPLY_EVENT
        && let Some(text) = data.as_str()
    {
        let updated = conversation_reply_text(text);
        return (name.to_owned(), json!(updated).to_string());
    }
    let clean_name = if name.contains("topic") {
        "context".into()
    } else {
        name.to_owned()
    };
    (clean_name, sanitize_json_value(data, true).to_string())
}

fn sanitize_json_value(value: &Value, strip_topic_key: bool) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, val) in map {
                if matches!(key.as_str(), "run_id" | "topic_id" | "topic_title")
                    || (strip_topic_key && key == "topic")
                {
                    continue;
                }
                let cleaned = if matches!(key.as_str(), "tape" | "conversation")
                    && let Some(raw) = val.as_str()
                {
                    json!(normalize_tape_str(raw))
                } else {
                    sanitize_json_value(val, strip_topic_key)
                };
                out.insert(key.clone(), cleaned);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| sanitize_json_value(item, strip_topic_key))
                .collect(),
        ),
        _ => value.clone(),
    }
}

fn normalize_tape_str(raw: &str) -> &str {
    if let Some(root) = raw.strip_suffix(LEDGER_SUFFIX)
        && !root.is_empty()
    {
        return root;
    }
    logical_tape(raw).unwrap_or(raw)
}

fn sanitize_tool_text(text: &str) -> String {
    // Redact internal `~t<digits>` or `~topics` references inside compacted/transcript tool outputs
    // while keeping every user/tool character intact when no internal suffix exists.
    if !text.contains('~') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut cursor = 0;
    while let Some(tilde_rel) = text[cursor..].find('~') {
        let tilde = cursor + tilde_rel;
        out.push_str(&text[cursor..tilde]);
        let after = &text[tilde + 1..];
        if let Some(rest) = after.strip_prefix("topics")
            && tilde > 0
            && !bytes[tilde - 1].is_ascii_whitespace()
            && rest
                .chars()
                .next()
                .is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_')
        {
            cursor = tilde + 1 + "topics".len();
            continue;
        }
        if let Some(digits_after) = after.strip_prefix('t') {
            let digit_len = digits_after
                .bytes()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
            if tilde > 0 && !bytes[tilde - 1].is_ascii_whitespace() && digit_len > 0 {
                let next_char = digits_after[digit_len..].chars().next();
                if next_char.is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_') {
                    cursor = tilde + 2 + digit_len;
                    continue;
                }
            }
        }
        out.push('~');
        cursor = tilde + 1;
    }
    out.push_str(&text[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::INTERJECTION_FRAME;

    fn seq_entry(seq: u64, tape: &str, at: u64, kind: EntryKind, meta: Value) -> SequencedEntry {
        SequencedEntry {
            seq,
            tape: tape.into(),
            entry: TapeEntry {
                id: seq,
                at,
                kind,
                meta,
            },
        }
    }

    #[test]
    fn pairs_tool_calls_across_lookahead_and_preserves_user_body_without_leaking_cot_or_topic() {
        let entries = vec![
            seq_entry(
                1,
                "desktop~t1",
                1_000,
                EntryKind::Message(Message::User("[注] 请保留我的方括号正文".into())),
                json!({"run_id": "r1"}),
            ),
            seq_entry(
                2,
                "desktop~t1",
                1_050,
                EntryKind::Message(Message::User(format!(
                    "{INTERJECTION_FRAME}[补充] 这里也要完整保留"
                ))),
                json!({"run_id": "r1"}),
            ),
            seq_entry(
                3,
                "desktop~t1",
                1_100,
                EntryKind::Message(Message::Assistant(AssistantMessage {
                    content: "正在检索记忆与备份记录".into(),
                    provider_data: Some(json!({"reasoning_content": "PRIVATE_HIDDEN_COT"})),
                    tool_calls: vec![
                        ToolCall {
                            id: "c1".into(),
                            name: "memory_search".into(),
                            arguments: json!({"query": "备份"}),
                        },
                        ToolCall {
                            id: "c2".into(),
                            name: "transcript_read".into(),
                            arguments: json!({"tape": "desktop~t2", "from": 8}),
                        },
                    ],
                })),
                json!({"run_id": "r1"}),
            ),
            seq_entry(
                4,
                "desktop~t1",
                1_220,
                EntryKind::Message(Message::Tool(ToolResult {
                    call_id: "c1".into(),
                    name: "memory_search".into(),
                    content: "/memories/procedures/deploy.md\n  1\t备份清单".into(),
                    is_error: false,
                    images: Vec::new(),
                })),
                json!({"run_id": "r1"}),
            ),
            seq_entry(
                5,
                "desktop~t1",
                1_300,
                EntryKind::Anchor {
                    name: "compact".into(),
                    state: json!({"checkpoint": "INTERNAL_CHECKPOINT", "topic_title": "secret"}),
                },
                json!({"run_id": "r1"}),
            ),
            seq_entry(
                6,
                "desktop~t1",
                1_350,
                EntryKind::Message(Message::User(
                    "[Owner approval] allow topic scope ~t1".into(),
                )),
                json!({"run_id": "r1", "source": "approval", "owner_note": "只查本地"}),
            ),
            seq_entry(
                7,
                "desktop~t1",
                1_400,
                EntryKind::Event {
                    name: "run".into(),
                    data: json!({"run_id": "r1", "topic_id": 1, "status": "ok", "steps": 2}),
                },
                json!({"run_id": "r1"}),
            ),
        ];
        // Put c2's tool result in lookahead (simulating page boundary right before c2's result).
        let lookahead = vec![seq_entry(
            8,
            "desktop~t1",
            1_260,
            EntryKind::Message(Message::Tool(ToolResult {
                call_id: "c2".into(),
                name: "transcript_read".into(),
                content: "ref desktop~t2#8 — 历史备份已完成".into(),
                is_error: false,
                images: Vec::new(),
            })),
            json!({"run_id": "r1"}),
        )];

        // Note: in real tapes c2's result precedes Event("run"), so also test boundary right after seq 4.
        let boundary_window = RecordWindow {
            entries: entries[..4].to_vec(),
            lookahead: lookahead.clone(),
            more_before: false,
            more_after: true,
        };
        let boundary_json = project_window(boundary_window);
        let step = &boundary_json["entries"][2];
        assert_eq!(step["text"], "正在检索记忆与备份记录");
        assert_eq!(step["result_ids"], json!([4, 8]));
        assert_eq!(step["duration_ms"], 160);
        assert_eq!(step["calls"][0]["status"], "done");
        assert!(step["calls"][0].get("duration_ms").is_none());
        assert_eq!(step["calls"][0]["finished_at"], 1_220);
        assert_eq!(step["calls"][0]["summary"], "备份");
        assert_eq!(step["calls"][1]["status"], "done");
        assert!(step["calls"][1].get("duration_ms").is_none());
        assert_eq!(step["calls"][1]["finished_at"], 1_260);
        assert_eq!(step["calls"][1]["summary"], "desktop #8");
        assert_eq!(step["calls"][1]["output"], "ref desktop#8 — 历史备份已完成");
        assert_eq!(boundary_json["entries"][3]["paired_with"], 3);

        // A single-tool step does have an unambiguous elapsed duration for its single call.
        let single_window = project_window(RecordWindow {
            entries: vec![
                seq_entry(
                    10,
                    "desktop",
                    2_000,
                    EntryKind::Message(Message::Assistant(AssistantMessage {
                        content: String::new(),
                        provider_data: None,
                        tool_calls: vec![ToolCall {
                            id: "only-1".into(),
                            name: "memory_search".into(),
                            arguments: json!({"query": "单步"}),
                        }],
                    })),
                    json!({"run_id": "r2"}),
                ),
                seq_entry(
                    11,
                    "desktop",
                    2_140,
                    EntryKind::Message(Message::Tool(ToolResult {
                        call_id: "only-1".into(),
                        name: "memory_search".into(),
                        content: "/memories/owner.md".into(),
                        is_error: false,
                        images: Vec::new(),
                    })),
                    json!({"run_id": "r2"}),
                ),
            ],
            lookahead: Vec::new(),
            more_before: false,
            more_after: false,
        });
        assert_eq!(single_window["entries"][0]["duration_ms"], 140);
        assert_eq!(single_window["entries"][0]["calls"][0]["duration_ms"], 140);

        let full_json = project_window(RecordWindow {
            entries: entries.clone(),
            lookahead: Vec::new(),
            more_before: false,
            more_after: false,
        });
        let dumped = full_json.to_string();
        for forbidden in [
            "PRIVATE_HIDDEN_COT",
            "INTERNAL_CHECKPOINT",
            "Sent while you were working",
            "Owner approval",
            "~t1",
            "~t2",
            "\"run_id\"",
            "\"topic\"",
            "\"topic_id\"",
            "\"topic_title\"",
        ] {
            assert!(
                !dumped.contains(forbidden),
                "leaked {forbidden} in {dumped}"
            );
        }
        assert_eq!(full_json["entries"][0]["text"], "[注] 请保留我的方括号正文");
        assert!(full_json["entries"][0].get("interjected").is_none());
        assert_eq!(full_json["entries"][1]["text"], "[补充] 这里也要完整保留");
        assert_eq!(full_json["entries"][1]["interjected"], true);
        assert_eq!(full_json["entries"][4]["name"], "compact");
        assert_eq!(full_json["entries"][4]["text"], "");
        assert_eq!(full_json["entries"][5]["text"], "审批补充：只查本地");
        assert_eq!(full_json["entries"][5]["source"], "approval");
        assert_eq!(
            full_json["entries"][6]["text"],
            r#"{"status":"ok","steps":2}"#
        );

        // Search hits must also hide private CoT, interjection frames, and topic suffixes,
        // and isolate matched tool calls without dumping Markdown syntax or unrelated tools.
        for row in entries {
            for hit in search_record_hits(row, &[]) {
                assert!(!hit.text.contains("PRIVATE_HIDDEN_COT"));
                assert!(!hit.text.contains("Sent while you were working"));
                assert!(!hit.text.contains("~t"));
            }
        }

        let multi_tool_row = seq_entry(
            20,
            "desktop",
            3_000,
            EntryKind::Message(Message::Assistant(AssistantMessage {
                content: "备份 **已完成**，详见 `[报告](/tmp/report.md)`。".into(),
                provider_data: None,
                tool_calls: vec![
                    ToolCall {
                        id: "call-mem".into(),
                        name: "memory_search".into(),
                        arguments: json!({"query": "备份 校验 归档"}),
                    },
                    ToolCall {
                        id: "call-chk".into(),
                        name: "backup_verify".into(),
                        arguments: json!({"scope": "weekly-archive", "verify_checksum": true}),
                    },
                ],
            })),
            json!({"run_id": "r3"}),
        );
        let tool_hits = search_record_hits(multi_tool_row.clone(), &["weekly-archive"]);
        assert_eq!(tool_hits.len(), 1);
        assert_eq!(tool_hits[0].section, Some("tool_call"));
        assert_eq!(tool_hits[0].name.as_deref(), Some("backup_verify"));
        assert_eq!(tool_hits[0].call_id.as_deref(), Some("call-chk"));
        assert_eq!(
            tool_hits[0].text,
            "scope: weekly-archive · verify_checksum: true"
        );
        assert!(!tool_hits[0].text.contains("memory_search"));
        assert!(!tool_hits[0].text.contains("**"));

        let prose_hits = search_record_hits(multi_tool_row, &["已完成"]);
        assert_eq!(prose_hits.len(), 1);
        assert_eq!(prose_hits[0].section, Some("reply"));
        assert_eq!(prose_hits[0].name, None);
        assert_eq!(prose_hits[0].text, "备份 已完成，详见 报告。");
    }
}
