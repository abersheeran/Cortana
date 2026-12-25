//! Per-topic mounting: a tool the model called through `mcp_call` on a server with
//! `mount = true` is recorded on the tape and registered natively from the next step until
//! the topic ends.
//!
//! The tape holds the only record. A topic's mounts are the `mcp_mount` events after the
//! last anchor, so a new topic or a compaction starts empty and a restart derives the same
//! set. Within a run the native tool table only grows, so the tools sent to the model change
//! at most once per step and only when a tool was mounted.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex as StdMutex, PoisonError},
};

use async_trait::async_trait;
use cortana_core::{BoxError, EntryKind, RunContext, TapeEntry, Tool, ToolContext, ToolSource};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::{gateway::Inner, tools};

/// The tape event that mounts a tool, `{"tool": "server__tool"}`.
pub(crate) const EVENT: &str = "mcp_mount";

/// Mount state the gateway shares with its tools, its hook, and its tool source.
#[derive(Default)]
pub(crate) struct Mounts {
    /// Held from reading a topic's mounts to appending one, so parallel calls neither mount a
    /// tool twice nor pass `max_mounted`.
    deciding: Mutex<()>,
    /// The mounted tools last returned on each tape, for the run that asked.
    runs: StdMutex<HashMap<String, RunTools>>,
}

/// The native tools of one run, in the order they were added.
struct RunTools {
    run_id: String,
    tools: Vec<(String, Arc<dyn Tool>)>,
}

/// The distinct tools mounted after the last anchor, in the order they were first mounted.
pub(crate) fn topic(entries: &[TapeEntry]) -> Vec<String> {
    let start = entries
        .iter()
        .rposition(|entry| matches!(entry.kind, EntryKind::Anchor { .. }))
        .map_or(0, |anchor| anchor + 1);
    let mut ids = Vec::<String>::new();
    for entry in &entries[start..] {
        if let EntryKind::Event { name, data } = &entry.kind
            && name == EVENT
            && let Some(id) = data.get("tool").and_then(Value::as_str)
            && !ids.iter().any(|known| known == id)
        {
            ids.push(id.to_owned());
        }
    }
    ids
}

/// Mounts `id` for the current topic unless it already is, and returns the line that ends the
/// call's result: that it is mounted, or that the topic is full. A tape failure is only
/// logged and mounts nothing.
pub(crate) async fn record(inner: &Inner, ctx: &ToolContext, id: &str) -> Option<String> {
    let _deciding = inner.mounts.deciding.lock().await;
    let tape = &ctx.run.tape;
    let mounted = match tape.entries().await {
        Ok(entries) => topic(&entries),
        Err(error) => {
            tracing::warn!(tool = id, %error, "cannot read the mounted MCP tools");
            return None;
        }
    };
    if mounted.iter().any(|known| known == id) {
        return None;
    }
    if mounted.len() >= inner.max_mounted {
        return Some(format!(
            "The current context already has the maximum of {} loaded tools. Keep calling {id} \
             with mcp_call.",
            inner.max_mounted
        ));
    }
    if let Err(error) = tape.event(EVENT, json!({"tool": id})).await {
        tracing::warn!(tool = id, %error, "cannot record an MCP mount");
        return None;
    }
    tracing::info!(tool = id, "mounted an MCP tool for the topic");
    Some(format!(
        "Loaded for the current context: {id}. From the next step, call it directly."
    ))
}

/// The tools the current topic of `entries` mounts that can still be registered, within
/// `max_mounted`.
pub(crate) fn available(inner: &Arc<Inner>, entries: &[TapeEntry]) -> Vec<String> {
    topic(entries)
        .into_iter()
        .take(inner.max_mounted)
        .filter(|id| tools::mounted(inner, id).is_some())
        .collect()
}

/// Forgets the tools of `run` once it ends.
pub(crate) fn finish(inner: &Inner, run: &RunContext) {
    let mut runs = inner
        .mounts
        .runs
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if runs
        .get(run.tape.name())
        .is_some_and(|tools| tools.run_id == run.run_id)
    {
        runs.remove(run.tape.name());
    }
}

/// The mounted tools as a kernel [`ToolSource`].
pub(crate) struct Source(pub(crate) Arc<Inner>);

#[async_trait]
impl ToolSource for Source {
    /// The run's tools from the step before, then the topic's new mounts that the catalog
    /// cache still lists. Never connects and never fails; without a server that sets
    /// `mount`, returns nothing and leaves the tape unread.
    async fn tools(&self, run: &RunContext) -> Result<Vec<Arc<dyn Tool>>, BoxError> {
        if self.0.owner.is_subagent(run) {
            return Ok(Vec::new());
        }
        let inner = &self.0;
        if !inner.servers.iter().any(|server| server.config.mount) {
            return Ok(Vec::new());
        }
        let ids = match run.tape.entries().await {
            Ok(entries) => topic(&entries),
            Err(error) => {
                tracing::warn!(%error, "cannot read the mounted MCP tools");
                Vec::new()
            }
        };
        let mut runs = inner
            .mounts
            .runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let current = runs
            .entry(run.tape.name().to_owned())
            .or_insert_with(|| RunTools {
                run_id: run.run_id.clone(),
                tools: Vec::new(),
            });
        if current.run_id != run.run_id {
            // A run that was cancelled never ended, so its tools are dropped here.
            *current = RunTools {
                run_id: run.run_id.clone(),
                tools: Vec::new(),
            };
        }
        for id in ids.into_iter().take(inner.max_mounted) {
            if current.tools.iter().any(|(known, _)| *known == id) {
                continue;
            }
            if let Some(tool) = tools::mounted(inner, &id) {
                current.tools.push((id, tool));
            }
        }
        Ok(current.tools.iter().map(|(_, tool)| tool.clone()).collect())
    }
}

#[cfg(test)]
#[path = "mount_tests.rs"]
mod tests;
