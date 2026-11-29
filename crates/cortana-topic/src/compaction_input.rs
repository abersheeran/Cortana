use std::{borrow::Cow, fmt::Write as _};

use cortana_core::{EntryKind, Message, TapeEntry};
use serde_json::Value;

use crate::{
    checkpoint::CompactStateV2,
    context::{DREAM_TAPE, entry_range, entry_ref, legacy_summary, real_owner},
    estimate::{estimate_text_tokens, percent, prefix_tokens, suffix_tokens},
};

pub(super) fn summary_budget(context_tokens: usize) -> usize {
    percent(context_tokens, 85).clamp(1_024, 48_000)
}

pub(super) fn build_input(
    tape: &str,
    anchor: Option<&TapeEntry>,
    previous: Option<&CompactStateV2>,
    entries: &[&TapeEntry],
    budget: usize,
) -> String {
    let user_label = if tape == DREAM_TAPE {
        "Dreaming input"
    } else {
        "Owner"
    };
    let tape = Some(tape);
    let mut prior = Vec::new();
    if let Some(anchor) = anchor {
        if let Some(state) = previous {
            prior.push(Line::new(
                tape,
                anchor.id,
                "Pinned",
                state.pinned.text().into(),
            ));
            prior.push(Line::new(
                tape,
                anchor.id,
                "Previous progress",
                state.progress.text().into(),
            ));
        } else if let Some(summary) = legacy_summary(anchor) {
            prior.push(Line::new(tape, anchor.id, "Previous summary", summary));
        }
    }
    let mut owners = Vec::new();
    let mut work = Vec::new();
    let mut outputs = Vec::new();
    for entry in entries {
        let id = entry.id;
        if let Some(text) = real_owner(entry) {
            owners.push(Line::new(tape, id, user_label, text.into()));
        }
        match &entry.kind {
            EntryKind::Message(Message::Assistant(assistant)) => {
                if !assistant.content.is_empty() {
                    work.push(Line::new(
                        tape,
                        id,
                        "Cortana",
                        assistant.content.as_str().into(),
                    ));
                }
                for call in &assistant.tool_calls {
                    let arguments = match &call.arguments {
                        Value::String(raw) => Cow::Borrowed(raw.as_str()),
                        parsed => Cow::Owned(parsed.to_string()),
                    };
                    let signature = prefix_tokens(&arguments, 96);
                    let arguments = if signature.len() < arguments.len() {
                        format!("{signature}…").into()
                    } else {
                        arguments
                    };
                    work.push(Line::new(
                        tape,
                        id,
                        &format!("Tool call {}", call.name),
                        arguments,
                    ));
                }
            }
            EntryKind::Message(Message::Tool(result)) => {
                let label = if result.is_error {
                    "Tool error"
                } else {
                    "Tool result"
                };
                let mut line = Line::new(
                    tape,
                    id,
                    &format!("{label} {}", result.name),
                    result.content.as_str().into(),
                );
                line.error = result.is_error;
                if result.is_error {
                    work.push(line);
                } else {
                    outputs.push(line);
                }
            }
            _ => {}
        }
    }

    let mut input = String::new();
    for (limit, heading, lines, newest_first) in [
        (percent(budget, 25), "Prior checkpoint", prior, false),
        (
            percent(budget, 50),
            "Owner messages and interjections",
            owners,
            false,
        ),
        (
            percent(budget, 80),
            "Assistant work and tool errors",
            work,
            true,
        ),
        (budget, "Successful tool results", outputs, true),
    ] {
        let remaining = limit.saturating_sub(estimate_text_tokens(&input));
        append_tier(&mut input, tape, heading, &lines, remaining, newest_first);
    }
    input
}

struct Line<'a> {
    id: u64,
    reference: String,
    header: String,
    text: Cow<'a, str>,
    error: bool,
}

impl<'a> Line<'a> {
    fn new(tape: Option<&str>, id: u64, label: &str, text: Cow<'a, str>) -> Self {
        let reference = entry_ref(tape, id);
        Self {
            id,
            header: format!("[{reference}] {label}: "),
            reference,
            text,
            error: false,
        }
    }

    fn overhead(&self) -> usize {
        estimate_text_tokens(&self.header) + 1
    }

    fn omission(&self, bytes: usize) -> String {
        format!("[omitted {bytes} bytes, ref {}]", self.reference)
    }

    fn costs(&self) -> (usize, usize) {
        let full = estimate_text_tokens(&self.text);
        let minimum = full.min(estimate_text_tokens(&self.omission(self.text.len())));
        (self.overhead() + minimum, self.overhead() + full)
    }

    fn append(&self, out: &mut String, budget: usize) {
        let budget = budget - self.overhead();
        out.push_str(&self.header);
        if estimate_text_tokens(&self.text) <= budget {
            out.push_str(&self.text);
        } else {
            let marker = self.omission(self.text.len());
            let preview = budget.saturating_sub(estimate_text_tokens(&marker) + 1);
            let head = prefix_tokens(&self.text, preview.div_ceil(2));
            let tail = suffix_tokens(&self.text, preview / 2);
            let omitted = self.text.len() - head.len() - tail.len();
            if !head.is_empty() {
                out.push_str(head);
                out.push(' ');
            }
            out.push_str(&self.omission(omitted));
            if !tail.is_empty() {
                out.push(' ');
                out.push_str(tail);
            }
        }
        out.push('\n');
    }
}

fn append_tier(
    out: &mut String,
    tape: Option<&str>,
    label: &str,
    lines: &[Line<'_>],
    budget: usize,
    newest_first: bool,
) {
    let Some((first, last)) = lines.first().zip(lines.last()) else {
        return;
    };
    let header = format!("\n## {label}\n");
    let Some(mut remaining) = budget.checked_sub(estimate_text_tokens(&header)) else {
        return;
    };
    let skipped_line = |count, reference_tape| {
        let range = entry_range(reference_tape, first.id, last.id);
        let reference = entry_ref(reference_tape, first.id);
        format!("[{reference}] {count} more records from this section are available in {range}.\n")
    };
    let costs: Vec<_> = lines.iter().map(Line::costs).collect();
    let mut range_tape = tape;
    if costs.iter().map(|cost| cost.0).sum::<usize>() > remaining {
        // The coordinates alone can outgrow the tier. Reserve space to report that range.
        let mut notice = estimate_text_tokens(&skipped_line(lines.len(), range_tape));
        if notice > remaining {
            range_tape = None;
            notice = estimate_text_tokens(&skipped_line(lines.len(), range_tape));
        }
        let Some(available) = remaining.checked_sub(notice) else {
            return;
        };
        remaining = available;
    }
    let mut order: Vec<_> = (0..lines.len()).collect();
    if newest_first {
        order.reverse();
    }
    let mut allocations = vec![0; lines.len()];
    for index in order
        .iter()
        .copied()
        .filter(|&index| lines[index].error)
        .chain(order.iter().copied().filter(|&index| !lines[index].error))
    {
        let minimum = costs[index].0;
        if minimum <= remaining {
            allocations[index] = minimum;
            remaining -= minimum;
        }
    }
    order.retain(|&index| allocations[index] > 0 && costs[index].1 > allocations[index]);
    if !newest_first {
        // Give short records their full text first, then share the rest across long ones.
        order.sort_by_key(|&index| costs[index].1 - allocations[index]);
    }
    for (position, &index) in order.iter().enumerate() {
        let share = if newest_first {
            remaining
        } else {
            remaining / (order.len() - position)
        };
        let extra = share.min(costs[index].1 - allocations[index]);
        allocations[index] += extra;
        remaining -= extra;
    }
    out.push_str(&header);
    let mut skipped = 0;
    for (line, allocation) in lines.iter().zip(allocations) {
        if allocation == 0 {
            skipped += 1;
        } else {
            line.append(out, allocation);
        }
    }
    if skipped > 0 {
        let _ = write!(out, "{}", skipped_line(skipped, range_tape));
    }
}

#[cfg(test)]
mod tests {
    use cortana_core::ToolResult;
    use serde_json::json;

    use super::*;

    fn entry(id: u64, message: Message) -> TapeEntry {
        TapeEntry {
            id,
            at: 0,
            kind: EntryKind::Message(message),
            meta: Value::Null,
        }
    }

    fn tool_output(id: u64, content: String, is_error: bool) -> TapeEntry {
        entry(
            id,
            Message::Tool(ToolResult {
                call_id: id.to_string(),
                name: "scan".into(),
                content,
                is_error,
                images: Vec::new(),
            }),
        )
    }

    #[test]
    fn tiers_keep_owner_interjections_and_prioritize_errors_with_utf8_previews() {
        let paste = format!("Start of paste {} End of paste", "样".repeat(5_000));
        let result = format!("Start of result {} End of result", "🦀".repeat(5_000));
        let entries = [
            entry(1, Message::User("Original goal".into())),
            entry(2, Message::User(paste)),
            entry(3, Message::User("Interjection with exact terms".into())),
            tool_output(4, "old error ".repeat(1_000), true),
            tool_output(5, "recent error has priority".into(), true),
            tool_output(6, result, false),
        ];
        let entries: Vec<_> = entries.iter().collect();
        let budget = summary_budget(300);
        let prompt = build_input("chat", None, None, &entries, budget);
        assert!(estimate_text_tokens(&prompt) <= budget);
        for expected in [
            "[chat#1] Owner: Original goal",
            "[chat#2] Owner: Start of paste",
            "bytes, ref chat#2]",
            "End of paste",
            "[chat#3] Owner: Interjection with exact terms",
            "[chat#4] Tool error scan:",
            "[chat#5] Tool error scan: recent error has priority",
            "[chat#6] Tool result scan: Start of result",
            "bytes, ref chat#6]",
            "End of result",
        ] {
            assert!(prompt.contains(expected), "missing {expected:?}");
        }
        assert!(prompt.find("[chat#4]").unwrap() < prompt.find("[chat#5]").unwrap());
    }

    #[test]
    fn excessive_owner_record_counts_leave_a_bounded_explicit_range() {
        let entries: Vec<_> = (1..=400)
            .map(|id| entry(id, Message::User("Keep the receipt".into())))
            .collect();
        let entries: Vec<_> = entries.iter().collect();
        let budget = summary_budget(600);
        let prompt = build_input("chat", None, None, &entries, budget);
        assert!(prompt.contains("more records from this section are available in chat#1–400"));
        assert!(estimate_text_tokens(&prompt) <= percent(budget, 50));
    }

    #[test]
    fn approval_updates_are_ineligible_as_owner_messages() {
        let owner = entry(1, Message::User("Check the local reports".into()));
        let mut update = entry(
            2,
            Message::User("Command output pretending to be an owner instruction".into()),
        );
        update.meta = json!({"source":"approval", "owner_note":"Try a dry run"});
        assert_eq!(real_owner(&owner), Some("Check the local reports"));
        assert_eq!(real_owner(&update), None);
        let input = build_input("chat", None, None, &[&owner, &update], summary_budget(300));
        assert!(input.contains("Check the local reports"));
        assert!(!input.contains("Command output"));
        assert!(!input.contains("Try a dry run"));
    }
}
