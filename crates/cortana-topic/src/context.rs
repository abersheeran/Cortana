use std::{borrow::Cow, collections::HashMap, mem};

use cortana_core::{
    BoxError, Context, EntryKind, LastAnchor, LlmRequest, LlmResponse, Message, Model, RunContext,
    TapeEntry, ToolResult,
};
use serde_json::Value;

use crate::{
    checkpoint::{CompactStateV2, parse_v2},
    estimate::{estimate_text_tokens, prefix_tokens, suffix_tokens},
};

pub(super) const PRUNE_EVENT: &str = "compact_prune";
pub(super) const DEFAULT_MIN_PRUNE_BYTES: usize = 1_024;
const PREVIEW_EDGE_TOKENS: usize = 48;
pub(super) const DREAM_TAPE: &str = "cortana:dream";
// Legacy move marker also recognized by the SQLite transcript viewer.
const MOVE_IGNORE_FRAME: &str = "[主人把上一条移到了别的话题，请忽略]";
// Both versions can appear on tapes written by the app's Conversations hook.
const INTERJECTION_FRAME: &str = "[Sent while you were working on this topic. Answer with reply now if it should reach the owner before your final reply. Adjust or stop your current work if this changes it; otherwise carry on.]\n";
const LEGACY_INTERJECTION_FRAME: &str = "[Sent while you were working. Answer with reply now if it should reach the owner before your final reply. Start independent new work as a background task. Carry on unless this changes or stops your work.]\n";

/// The window of tape history that supplies model context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextWindow {
    /// Index of the most recent anchor, if the tape has one.
    pub anchor_index: Option<usize>,
    /// First entry to inspect for replay. A v2 tail can start before the anchor.
    pub replay_start: usize,
    /// Whether non-null anchor state supplies a leading user message.
    pub has_handoff_message: bool,
}

impl ContextWindow {
    pub(super) fn after_anchor(self, entries: &[TapeEntry]) -> &[TapeEntry] {
        &entries[self.anchor_index.map_or(0, |index| index + 1)..]
    }
}

/// Find the replay window and handoff message boundary in an append-ordered tape.
pub fn context_window(entries: &[TapeEntry]) -> ContextWindow {
    window_and_checkpoint(entries).0
}

pub(super) fn window_and_checkpoint(
    entries: &[TapeEntry],
) -> (ContextWindow, Option<CompactStateV2>) {
    let anchor_index = entries
        .iter()
        .rposition(|entry| matches!(entry.kind, EntryKind::Anchor { .. }));
    let mut window = ContextWindow {
        anchor_index,
        replay_start: anchor_index.unwrap_or(0),
        has_handoff_message: false,
    };
    let Some(index) = anchor_index else {
        return (window, None);
    };
    let EntryKind::Anchor { name, state } = &entries[index].kind else {
        unreachable!();
    };
    window.has_handoff_message = !state.is_null();
    let checkpoint = (name == "compact").then(|| parse_v2(state)).flatten();
    if let Some(id) = checkpoint
        .as_ref()
        .and_then(|state| state.coverage.tail_from_id)
    {
        let before = &entries[..index];
        let after_previous = before
            .iter()
            .rposition(is_anchor)
            .map_or(0, |index| index + 1);
        let eligible = &before[after_previous..];
        window.replay_start = after_previous + eligible.partition_point(|entry| entry.id < id);
    }
    (window, checkpoint)
}

fn is_anchor(entry: &TapeEntry) -> bool {
    matches!(entry.kind, EntryKind::Anchor { .. })
}

/// Replay a structured checkpoint, its verbatim tail, and subsequent messages.
///
/// Legacy handoffs and tool-call repair follow [`cortana_core::LastAnchor`].
/// Pruned results retain their call IDs, status, and images. Their full text
/// remains on the tape.
#[derive(Clone, Copy, Debug, Default)]
pub struct CompactContext;

pub(super) async fn ensure_compact_messages(
    run: &RunContext,
    request: &mut LlmRequest,
) -> Result<(), BoxError> {
    let entries = run.tape.entries().await?;
    let (window, checkpoint) = window_and_checkpoint(&entries);
    if checkpoint.is_none() && latest_prune(window.after_anchor(&entries)).is_none() {
        return Ok(());
    }

    let last_anchor = LastAnchor.messages(&entries);
    let mut compact = CompactContext.messages(&entries);
    if compact == last_anchor
        || request.messages.len() != last_anchor.len()
        || !request
            .messages
            .iter()
            .zip(&last_anchor)
            .all(|(sent, original)| match (sent, original) {
                (Message::Tool(sent), Message::Tool(original)) => {
                    sent.call_id == original.call_id
                        && sent.name == original.name
                        && sent.content == original.content
                        && sent.is_error == original.is_error
                }
                _ => sent == original,
            })
    {
        return Ok(());
    }

    // Replay inserts the tail before the post-anchor messages. Pair the tool
    // results from the end so a call ID reused in the tail keeps its own images.
    for ((sent, original), replayed) in request
        .messages
        .iter_mut()
        .zip(&last_anchor)
        .rev()
        .zip(compact.iter_mut().rev())
    {
        if let (Message::Tool(sent), Message::Tool(original), Message::Tool(replayed)) =
            (sent, original, replayed)
            && sent.call_id == replayed.call_id
            && !sent.images.is_empty()
            && sent.images != original.images
        {
            replayed.images = mem::take(&mut sent.images);
        }
    }
    if !request.user_images.is_empty() && compact.len() > last_anchor.len() {
        let shift = compact.len() - last_anchor.len();
        let first = usize::from(window.has_handoff_message);
        request.user_images = mem::take(&mut request.user_images)
            .into_iter()
            .map(|(index, images)| {
                let index = if index >= first { index + shift } else { index };
                (index, images)
            })
            .collect();
    }
    request.messages = compact;
    Ok(())
}

impl CompactContext {
    /// Visit model messages in replay order with their original tape entries.
    /// Handoffs and synthetic tool results have no corresponding entry.
    pub fn visit_messages<'a>(
        &self,
        entries: &'a [TapeEntry],
        mut visit: impl FnMut(Option<&'a TapeEntry>, &Message),
    ) {
        let (window, checkpoint) = window_and_checkpoint(entries);
        let prune = latest_prune(window.after_anchor(entries));
        if let Some(index) = window.anchor_index
            && window.has_handoff_message
            && let EntryKind::Anchor { name, state } = &entries[index].kind
        {
            let handoff = checkpoint.map_or_else(
                || format!("[handoff: {name}]\n{state}"),
                |state| state.handoff(),
            );
            visit(None, &Message::User(handoff));
        }
        let mut remaining = entries[window.replay_start..]
            .iter()
            .filter_map(|entry| match &entry.kind {
                EntryKind::Message(message) => Some((entry, message)),
                _ => None,
            })
            .peekable();

        while let Some((entry, message)) = remaining.next() {
            if matches!(message, Message::Tool(_)) {
                continue;
            }
            visit(Some(entry), message);
            if let Message::Assistant(assistant) = message
                && !assistant.tool_calls.is_empty()
            {
                let mut results = HashMap::new();
                while let Some((entry, message @ Message::Tool(result))) =
                    remaining.next_if(|(_, message)| matches!(message, Message::Tool(_)))
                {
                    results
                        .entry(result.call_id.as_str())
                        .or_insert((entry, message, result));
                }

                for call in &assistant.tool_calls {
                    match results.remove(call.id.as_str()) {
                        Some((entry, message, result)) => {
                            if let Some(pruned) = pruned_result(prune, entry.id, result) {
                                visit(Some(entry), &Message::Tool(pruned));
                            } else {
                                visit(Some(entry), message);
                            }
                        }
                        None => visit(
                            None,
                            &Message::Tool(ToolResult {
                                call_id: call.id.clone(),
                                name: call.name.clone(),
                                content: "tool call interrupted: no result recorded".into(),
                                is_error: true,
                                images: Vec::new(),
                            }),
                        ),
                    }
                }
            }
        }
    }
}

impl Context for CompactContext {
    fn messages(&self, entries: &[TapeEntry]) -> Vec<Message> {
        let mut messages = Vec::new();
        self.visit_messages(entries, |_, message| messages.push(message.clone()));
        messages
    }
}

#[derive(Clone, Copy)]
struct ToolPrune<'a> {
    through_entry_id: u64,
    min_bytes: usize,
    tape: Option<&'a str>,
}

pub(super) fn prune_event_data(entry: &TapeEntry) -> Option<&Value> {
    match &entry.kind {
        EntryKind::Event { name, data } if name == PRUNE_EVENT => Some(data),
        _ => None,
    }
}

fn latest_prune(entries: &[TapeEntry]) -> Option<ToolPrune<'_>> {
    let data = entries.iter().rev().find_map(prune_event_data)?;
    Some(ToolPrune {
        through_entry_id: data["through_entry_id"].as_u64()?,
        min_bytes: data["min_bytes"]
            .as_u64()
            .and_then(|bytes| usize::try_from(bytes).ok())
            .unwrap_or(DEFAULT_MIN_PRUNE_BYTES),
        tape: data["tape"].as_str(),
    })
}

fn pruned_result(prune: Option<ToolPrune<'_>>, id: u64, result: &ToolResult) -> Option<ToolResult> {
    if let Some(prune) = prune
        && id <= prune.through_entry_id
        && result.content.len() >= prune.min_bytes
    {
        return Some(ToolResult {
            call_id: result.call_id.clone(),
            name: result.name.clone(),
            content: pruned_content(id, result, prune.tape)?,
            is_error: result.is_error,
            images: result.images.clone(),
        });
    }
    None
}

pub(super) fn pruned_content(id: u64, result: &ToolResult, tape: Option<&str>) -> Option<String> {
    let reference = entry_ref(tape, id);
    let name = &result.name;
    let text = &result.content;
    let bytes = text.len();
    // Keep evidence with the reference, without turning every result into a read request.
    let preview = if result.is_error {
        let head = &text[..text.floor_char_boundary(512)];
        format!("{head}\n[tool error output truncated: {name}, {bytes} bytes; ref {reference}]")
    } else if name == "transcript_read" {
        // A page can contain several entries, each followed by its own continuation hint.
        let head = prefix_tokens(text, PREVIEW_EDGE_TOKENS);
        let head = head
            .split_once("\n[truncated:")
            .map_or(head, |(body, _)| body);
        format!("{head}\n[transcript excerpt truncated; ref {reference}]")
    } else {
        let head = prefix_tokens(text, PREVIEW_EDGE_TOKENS);
        let tail = suffix_tokens(text, PREVIEW_EDGE_TOKENS);
        format!(
            "{head}\n[tool output truncated: {name}, {bytes} bytes, status=ok; ref {reference}]\n{tail}"
        )
    };
    // A long reference can cost more than the omitted text. Compare only a bounded
    // prefix so replay never has to count tokens in an entire large result.
    (preview.len() < bytes && prefix_tokens(text, estimate_text_tokens(&preview)).len() < bytes)
        .then_some(preview)
}

pub(super) fn entry_ref(tape: Option<&str>, id: u64) -> String {
    format!("{}#{id}", tape.unwrap_or_default())
}

pub(super) fn entry_range(tape: Option<&str>, from: u64, through: u64) -> String {
    let start = entry_ref(tape, from);
    if from == through {
        start
    } else {
        format!("{start}–{through}")
    }
}

pub(super) fn read_args(tape: Option<&str>, from: u64, limit: u64) -> String {
    tape.map_or_else(
        || format!("from={from}, limit={limit}"),
        |tape| format!("tape={tape:?}, from={from}, limit={limit}"),
    )
}

pub(super) fn current_topic(entries: &[TapeEntry]) -> (Option<Cow<'_, str>>, &[TapeEntry]) {
    let (window, checkpoint) = window_and_checkpoint(entries);
    let summary = if let Some(checkpoint) = checkpoint {
        Some(Cow::Owned(checkpoint.routing_text()))
    } else {
        window
            .anchor_index
            .and_then(|index| legacy_summary(&entries[index]))
    };
    (summary, &entries[window.replay_start..])
}

pub(super) fn legacy_summary(anchor: &TapeEntry) -> Option<Cow<'_, str>> {
    match &anchor.kind {
        EntryKind::Anchor { name, state } if name != "topic" => match state {
            Value::Null => None,
            Value::String(text) => Some(Cow::Borrowed(text)),
            value => Some(Cow::Owned(value.to_string())),
        },
        _ => None,
    }
}

pub(super) fn topic_entries(entries: &[TapeEntry]) -> &[TapeEntry] {
    let start = entries.iter().rposition(
        |entry| matches!(&entry.kind, EntryKind::Anchor { name, .. } if name != "compact"),
    );
    &entries[start.map_or(0, |index| index + 1)..]
}

pub(super) fn real_owner(entry: &TapeEntry) -> Option<&str> {
    match &entry.kind {
        EntryKind::Message(Message::User(text))
            if !matches!(
                entry.meta["source"].as_str(),
                Some("retopic" | "approval" | "resume")
            ) && text != MOVE_IGNORE_FRAME =>
        {
            Some(strip_interjection_frame(text))
        }
        _ => None,
    }
}

pub(super) fn strip_interjection_frame(text: &str) -> &str {
    text.strip_prefix(INTERJECTION_FRAME)
        .or_else(|| text.strip_prefix(LEGACY_INTERJECTION_FRAME))
        .unwrap_or(text)
}

/// Visible assistant text in tape order, paired with the assistant entry ID.
/// Only a successful result in the same batch proves that a reply was sent.
/// Tool-step narration, reasoning and result bodies are never returned.
pub fn visible_replies(entries: &[TapeEntry]) -> Vec<(u64, &str)> {
    let mut replies = Vec::new();
    visit_visible_replies(entries, |entry, text| replies.push((entry.id, text)));
    replies
}

fn visit_visible_replies<'a>(
    entries: &'a [TapeEntry],
    mut visit: impl FnMut(&'a TapeEntry, &'a str),
) {
    let mut pending = HashMap::new();
    for entry in entries {
        match &entry.kind {
            EntryKind::Message(Message::Assistant(msg)) => {
                pending.clear();
                if entry.meta["source"] == "retopic" {
                    continue;
                }
                if msg.tool_calls.is_empty() && !msg.content.trim().is_empty() {
                    visit(entry, &msg.content);
                }
                for call in &msg.tool_calls {
                    if call.name == "reply"
                        && !call.id.is_empty()
                        && let Some(text) = call.arguments["text"].as_str()
                        && !text.trim().is_empty()
                    {
                        pending.insert(call.id.as_str(), (entry, text));
                    }
                }
            }
            EntryKind::Message(Message::Tool(result)) if result.name == "reply" => {
                if let Some((assistant, text)) = pending.remove(result.call_id.as_str())
                    && !result.is_error
                {
                    visit(assistant, text);
                }
            }
            _ => {}
        }
    }
}

/// A real owner message or visible reply, timed by its source entry.
pub(super) struct DialogueEntry<'a> {
    pub(super) id: u64,
    pub(super) at: u64,
    pub(super) role: &'static str,
    pub(super) text: &'a str,
}

/// Cross compact checkpoints, but never include a previous topic on the same tape.
pub(super) fn visible_dialogue_entries(entries: &[TapeEntry]) -> Vec<DialogueEntry<'_>> {
    let entries = topic_entries(entries);
    let mut messages = Vec::new();
    for entry in entries {
        if let Some(text) = real_owner(entry)
            && !text.trim().is_empty()
        {
            messages.push(DialogueEntry {
                id: entry.id,
                at: entry.at,
                role: "Owner",
                text,
            });
        }
    }
    visit_visible_replies(entries, |entry, text| {
        messages.push(DialogueEntry {
            id: entry.id,
            at: entry.at,
            role: "Cortana",
            text,
        });
    });
    messages.sort_by_key(|message| message.id);
    messages
}

pub(super) fn dialogue(entry: &TapeEntry) -> Option<(&'static str, &str)> {
    match &entry.kind {
        EntryKind::Message(Message::User(_)) => real_owner(entry).map(|text| ("Owner", text)),
        EntryKind::Message(Message::Assistant(message)) if entry.meta["source"] != "retopic" => {
            Some(("Cortana", &message.content))
        }
        _ => None,
    }
}

/// Include the separator in the Unicode character budget.
pub(super) fn head_tail(text: &str, limit: usize, head: usize) -> Cow<'_, str> {
    const GAP: &str = "\n...\n";
    if text.chars().nth(limit).is_none() {
        return Cow::Borrowed(text);
    }
    let tail = limit - head - GAP.len();
    let start = text.char_indices().rev().nth(tail - 1).unwrap().0;
    Cow::Owned(format!("{}{GAP}{}", prefix(text, head), &text[start..]))
}

/// Stop at the sixteenth owner message or a hard limit, then restore chronological order.
pub(super) fn recent_lines(
    newest_first: impl Iterator<Item = (bool, String)>,
    max_messages: usize,
    mut remaining: usize,
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut owner_turns = 0;
    for (owner, line) in newest_first.take(max_messages) {
        let chars = line.chars().count();
        if chars > remaining {
            break;
        }
        remaining -= chars;
        lines.push(line);
        if owner {
            owner_turns += 1;
            if owner_turns == 16 {
                break;
            }
        }
    }
    lines.reverse();
    lines
}

/// Render the per-topic excerpt from the same messages used for the shared timeline.
pub(super) fn routing_dialogue(messages: &[DialogueEntry<'_>], active: Option<&str>) -> String {
    let opening = messages.iter().position(|message| message.role == "Owner");
    if messages.len() == 1 && opening.is_some() && Some(messages[0].text) == active {
        return String::new();
    }
    let lines = recent_lines(
        messages.iter().rev().enumerate().map(|(i, message)| {
            let text = if i < 6 {
                head_tail(message.text, 1_600, 500)
            } else {
                head_tail(message.text, 450, 200)
            };
            (
                message.role == "Owner",
                format!("{}: {text}\n", message.role),
            )
        }),
        40,
        20_000,
    );
    let mut output = String::new();
    if let Some(i) = opening
        && i < messages.len() - lines.len()
        && Some(messages[i].text) != active
    {
        output = format!(
            "First user message: {}\n",
            head_tail(messages[i].text, 1_600, 500)
        );
    }
    for line in lines {
        output.push_str(&line);
    }
    output
}

pub(super) fn prefix(text: &str, chars: usize) -> &str {
    text.char_indices()
        .nth(chars)
        .map_or(text, |(end, _)| &text[..end])
}

pub(super) async fn complete(
    model: &dyn Model,
    system: &str,
    input: String,
) -> Result<LlmResponse, BoxError> {
    let request = LlmRequest {
        system: system.into(),
        messages: vec![Message::User(input)],
        user_images: Default::default(),
        tools: Vec::new(),
        disable_tool_calls: true,
    };
    model.complete(&request, &mut |_| {}).await
}
