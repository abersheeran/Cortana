use cortana_core::{EntryKind, Message, RunContext, Tape, TapeEntry, ToolCall, ToolContext};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{DenialLedger, denials::DenialRecord, input};
/// Use the same topic and MCP prompt boundaries for denials and evidence.
pub(super) use crate::policy::owner_context::boundary;
use crate::{
    claude_prompts::Owners,
    policy::owner_context::{self, Conversation, owner_entries, receipt},
};

/// Compare owner evidence, topic boundaries and refusals after each decision.
/// Unrelated progress cannot starve review.
#[derive(Default, PartialEq, Serialize)]
pub(super) struct Context {
    /// Verified conversation messages up to the task receipt, if linked.
    pub(super) owner_messages: Vec<String>,
    is_recurring_task: bool,
    task_origin_unlinked: bool,
    owner_messages_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    owner_goal: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    owner_directives: Vec<String>,
    #[serde(skip)]
    last_owner: u64,
    later_owner_messages: Vec<String>,
    #[serde(flatten)]
    conversation: Conversation,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    prior_claude_prompts: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    recent_actions: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    origin_recent_actions: Vec<Value>,
    #[serde(skip)]
    /// Refusals from the same topic and the task itself.
    pub(super) denials: Vec<DenialRecord>,
    #[serde(skip)]
    boundary: usize,
    #[serde(skip)]
    task_note: u64,
}

/// Resolve the conversation through the bound app, never through task arguments.
pub(super) fn origin(owners: &Owners, run: &RunContext) -> Option<Tape> {
    if cortana_live::is_task(run) {
        owner_context::task_origin(owners, run)
    } else {
        Some(run.tape.clone())
    }
}

impl Context {
    /// Include verified follow-ups even if the original request is outside the window.
    pub(super) fn has_owner_messages(&self) -> bool {
        !self.owner_messages.is_empty() || !self.later_owner_messages.is_empty()
    }

    /// Reconstruct verified instructions and the evidence needed to detect stale decisions.
    pub(super) async fn read(
        ctx: &ToolContext,
        origin: &Tape,
        ledger: Option<&DenialLedger>,
        home: Option<&std::path::Path>,
    ) -> Option<Self> {
        let run = &ctx.run;
        let source = origin.entries().await.ok()?;
        let reset = boundary(&source);
        let window = &source[reset..];
        let mut windows = vec![(origin, reset, window)];
        let mut context = Self {
            boundary: reset,
            conversation: owner_context::conversation(window),
            ..Self::default()
        };
        let mut created = None;
        let task_entries;
        if cortana_live::is_task(run) {
            if let Some(receipt) = receipt(window, cortana_live::task_id(run)?) {
                created = Some(receipt.id);
                context.is_recurring_task = receipt.recurring;
                context.origin_recent_actions = owner_context::origin_actions(receipt.before);
            } else {
                // A subtask's receipt lives on the parent task tape. The
                // scheduler still identifies its original conversation.
                context.task_origin_unlinked = true;
            }
            task_entries = run.tape.entries().await.ok()?;
            let start = boundary(&task_entries);
            windows.push((&run.tape, start, &task_entries[start..]));
        }

        let run_entries = windows.last()?.2;
        let (history, concurrent) = owner_context::before_call(run_entries, &ctx.call.id);
        context.recent_actions = owner_context::recent_actions(history, concurrent);
        context.prior_claude_prompts = prior_prompts(history, &ctx.call);

        let mut messages = Vec::new();
        let mut last = None;
        for (index, (_, _, entries)) in windows.iter().enumerate() {
            let task = index != 0;
            for (entry, text) in owner_entries(entries, task) {
                if text.trim().is_empty() || text.chars().all(crate::policy::paths::invisible) {
                    continue;
                }
                if task {
                    context.task_note = entry.id;
                } else {
                    context.last_owner = entry.id;
                    // Approval receipts carry the refusal itself. They do
                    // not constitute a new instruction lifting that refusal.
                    if entry.meta["source"].is_null() {
                        last = Some((entry.id, entry.at));
                    }
                }
                let later = task || created.is_some_and(|id| entry.id > id);
                messages.push((entry.at, later, text));
            }
        }
        (
            context.owner_messages,
            context.later_owner_messages,
            context.owner_messages_truncated,
        ) = owner_context::bounded_messages(messages);
        // A checkpoint may have carried over pinned fields from before an MCP prompt.
        if context.owner_messages_truncated && !owner_context::has_mcp_prompt(&source) {
            context.pinned(window);
        }
        // Refusals affect permission decisions only, never question freshness.
        if let Some(ledger) = ledger {
            context.denials = ledger.snapshot(&windows, home, last)?;
        }
        Some(context)
    }

    fn pinned(&mut self, entries: &[TapeEntry]) {
        let Some(pinned) = owner_context::pinned(entries) else {
            return;
        };
        self.owner_goal = pinned["goal"]
            .as_str()
            .map(|s| input::excerpt(&input::owner_text(s), 2048));
        self.owner_directives = pinned["directives"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|d| d["text"].as_str())
            .take(16)
            .map(|s| input::excerpt(&input::owner_text(s), 512))
            .collect();
    }
}

// Task handoffs delimit occurrences, including retries with a new kernel run ID.
fn prior_prompts(entries: &[TapeEntry], current: &ToolCall) -> Vec<String> {
    let session = current.arguments["session"].as_str();
    let mut prompts = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let EntryKind::Message(Message::Assistant(message)) = &entry.kind else {
            continue;
        };
        for call in &message.tool_calls {
            if call.name != current.name {
                continue;
            }
            if let Some(session) = session {
                let matches = match call.arguments["session"].as_str() {
                    Some(id) => id == session,
                    None => started_session(&entries[index..], call, session),
                };
                if !matches {
                    continue;
                }
            }
            if let Some(prompt) = call.arguments["prompt"].as_str() {
                prompts.push(prompt);
            }
        }
    }
    owner_context::text_window(prompts.into_iter(), 2_048, 768, 6, 8_192)
}

// Call IDs can repeat in another batch. Decode only the session ID, never result text.
fn started_session(batch: &[TapeEntry], call: &ToolCall, session: &str) -> bool {
    #[derive(Deserialize)]
    struct Started {
        #[serde(alias = "session")]
        session_id: String,
    }
    for entry in &batch[1..] {
        match &entry.kind {
            EntryKind::Message(Message::Assistant(_)) => break,
            EntryKind::Message(Message::Tool(result))
                if !call.id.is_empty()
                    && result.call_id == call.id
                    && result.name == call.name
                    && entry.meta["run_id"] == batch[0].meta["run_id"] =>
            {
                return !result.is_error
                    && serde_json::from_str::<Started>(&result.content)
                        .is_ok_and(|started| started.session_id == session);
            }
            _ => (),
        }
    }
    false
}
