//! Context selects and repairs the conversation sent to a model.

use std::collections::HashMap;

use crate::{EntryKind, Message, TapeEntry, ToolResult};

/// A strategy for selecting model messages from tape entries in append order.
pub trait Context: Send + Sync {
    /// Project the tape history into the next model request.
    fn messages(&self, entries: &[TapeEntry]) -> Vec<Message>;
}

/// Replay messages since the last anchor, with tool results in call order.
///
/// Events are omitted. Non-null anchor state becomes a user message. Missing
/// tool results become error results, and results without a call are dropped.
#[derive(Clone, Copy, Debug, Default)]
pub struct LastAnchor;

impl Context for LastAnchor {
    fn messages(&self, entries: &[TapeEntry]) -> Vec<Message> {
        let start = entries
            .iter()
            .rposition(|entry| matches!(entry.kind, EntryKind::Anchor { .. }))
            .unwrap_or(0);
        let mut messages = Vec::new();
        if let Some(TapeEntry {
            kind: EntryKind::Anchor { name, state },
            ..
        }) = entries.get(start)
            && !state.is_null()
        {
            messages.push(Message::User(format!("[handoff: {name}]\n{state}")));
        }
        let mut remaining = entries[start..]
            .iter()
            .filter_map(|entry| match &entry.kind {
                EntryKind::Message(message) => Some(message),
                _ => None,
            })
            .peekable();

        while let Some(message) = remaining.next() {
            if matches!(message, Message::Tool(_)) {
                continue;
            }
            messages.push(message.clone());
            if let Message::Assistant(assistant) = message
                && !assistant.tool_calls.is_empty()
            {
                let mut results = HashMap::new();
                while let Some(Message::Tool(result)) =
                    remaining.next_if(|message| matches!(message, Message::Tool(_)))
                {
                    results.entry(result.call_id.as_str()).or_insert(result);
                }

                for call in &assistant.tool_calls {
                    let result = results
                        .remove(call.id.as_str())
                        .cloned()
                        .unwrap_or_else(|| ToolResult {
                            call_id: call.id.clone(),
                            name: call.name.clone(),
                            content: "tool call interrupted: no result recorded".into(),
                            is_error: true,
                            images: Vec::new(),
                        });
                    messages.push(Message::Tool(result));
                }
            }
        }
        messages
    }
}
