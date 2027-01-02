use std::collections::VecDeque;

use cortana_core::ToolCall;

use super::{calls_hash, fnv1a};

const WINDOW: usize = 8;

// Only remember coordinates, never the transcript, page contents or field values.
#[derive(Default)]
pub(super) struct Observations {
    recent: VecDeque<Batch>,
    since_warning: usize,
}

#[derive(Default)]
pub(super) struct Batch {
    reads: Vec<Read>,
    views: Vec<(u64, u64)>,
    actions: Vec<u64>,
    shell: bool,
    backtrack: bool,
    reread: bool,
    revisit: bool,
}

struct Read {
    tape: u64,
    from: u64,
    entries: u64,
    start: u64,
    end: u64,
}

impl Read {
    fn overlaps(&self, old: &Self) -> bool {
        if self.tape != old.tape
            || self.from < old.from
            || self.from.saturating_add(self.entries) > old.from.saturating_add(old.entries)
        {
            return false;
        }
        let shared = self
            .end
            .min(old.end)
            .saturating_sub(self.start.max(old.start));
        // Allow paging forward with a little context from the previous page.
        shared > (self.end - self.start) / 2
    }
}

impl Batch {
    pub(super) fn record(&mut self, call: &ToolCall) {
        // Keep comparison work bounded even for unusually large parallel batches.
        if self.reads.len() + self.views.len() + self.actions.len() >= 32 {
            return;
        }
        self.shell |= call.name == "shell";
        let args = &call.arguments;
        if call.name == "transcript_read" {
            let Some(tape) = args["tape"].as_str() else {
                return;
            };
            let start = args["char_offset"].as_u64().unwrap_or(0);
            let entries = args["limit"]
                .as_u64()
                .unwrap_or(if start == 0 { 40 } else { 1 });
            let size =
                args["char_limit"]
                    .as_u64()
                    .unwrap_or(if entries == 1 { 20_000 } else { 2_000 });
            self.reads.push(Read {
                tape: fnv1a(tape.bytes()),
                from: args["from"].as_u64().unwrap_or(1),
                entries,
                start,
                end: start.saturating_add(size.min(50_000)),
            });
            return;
        }

        let (name, params) = if call.name == "mcp_call" {
            (
                args["name"].as_str().unwrap_or_default(),
                &args["arguments"],
            )
        } else {
            (call.name.as_str(), args)
        };
        let (server, op) = name.rsplit_once("__").unwrap_or(("", name));
        let target = || {
            super::hash_words([
                fnv1a(server.bytes()),
                fnv1a(params["tabId"].to_string().bytes()),
            ])
        };
        match op {
            "browser_snapshot" => self
                .views
                .push((target(), calls_hash(std::slice::from_ref(call)))),
            "browser_click" | "browser_type" | "browser_press_key" | "browser_navigate" => {
                self.actions.push(target());
            }
            _ => {}
        }
    }
}

impl Observations {
    // Score a batch once regardless of fan-out or tool completion order.
    pub(super) fn finish(&mut self, mut batch: Batch) -> bool {
        if !batch.actions.is_empty() {
            self.recent.clear();
        }
        if self.recent.len() == WINDOW {
            self.recent.pop_front();
        }
        batch.reread = batch.reads.iter().any(|read| {
            self.recent
                .iter()
                .flat_map(|old| &old.reads)
                .any(|old| read.overlaps(old))
        });
        batch.backtrack = batch.reads.iter().any(|read| {
            self.recent
                .iter()
                .flat_map(|s| &s.reads)
                .any(|old| read.tape == old.tape && read.from == old.from && read.start < old.start)
        });
        batch.revisit = batch.views.iter().any(|view| {
            self.recent.iter().any(|old| old.actions.contains(&view.0))
                && self.recent.iter().any(|old| old.views.contains(view))
        });
        let reviewing = batch.revisit || batch.reread || batch.backtrack;
        self.recent.push_back(batch);
        self.since_warning = (self.since_warning + 1).min(WINDOW);
        reviewing
    }

    pub(super) fn stuck(&self, warned: bool) -> bool {
        let mut steps = self.recent.iter().rev().take(self.since_warning);
        steps.clone().filter(|s| s.reread).count() >= 3
            // Rechecking a view while debugging is only a soft signal. To
            // escalate, require backtracking or overlapping reads as well.
            || (steps.clone().any(|s| s.revisit)
                && steps.clone().filter(|s| !s.reads.is_empty()).count() >= 2
                && steps.any(|s| s.backtrack || s.reread || (!warned && s.shell)))
    }

    pub(super) fn nudge(&mut self) {
        // Require new evidence to escalate, but retain the coordinates already seen.
        self.since_warning = 0;
    }
}
