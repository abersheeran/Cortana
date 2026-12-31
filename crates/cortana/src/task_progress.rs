//! Live execution progress tracking for scheduled tasks.
//!
//! Collects real-time kernel step/tool events, non-blocking deferred approval counts,
//! and allowlisted Claude Code sub-activities in memory for the Desktop UI.
//! Never forwards intermediate task steps to Telegram, never exposes internal topic names,
//! and uses allowlist-only minimal disclosure for tool targets and errors.

use std::{
    collections::{HashMap, VecDeque},
    num::NonZeroU64,
    path::Path,
    sync::{Arc, Mutex},
    time::Instant,
};

use async_trait::async_trait;
use cortana_claude_code::{
    Activity as ClaudeActivity, Observer as ClaudeObserver, WaitOutcome, origin_only_url,
    summarize_shell_command,
};
use cortana_core::{
    BoxError, EntryKind, Error, Hook, LlmRequest, LlmResponse, Message, RunContext, RunEvent,
    RunOutput, ToolContext, Usage,
};
use cortana_live::{TaskObserver, TaskOutcome, TaskRetryInfo, TaskRunInfo, task_id};
use serde::Serialize;
use serde_json::{Value, json};

use crate::desktop::{Desktop, now};

const MAX_TOOL_ACTIVITIES: usize = 40;
const MAX_LATEST_REPLIES: usize = 64;
const SUMMARY_CHARS: usize = 120;

/// Allowlisted, in-memory sub-activity emitted by a long-running tool such as `claude_code`.
#[derive(Clone, Debug, Serialize)]
pub(super) struct ToolActivity {
    pub id: String,
    pub kind: &'static str,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub status: &'static str,
    pub started_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
}

/// Live tool call trace within a running task step (allowlist-only minimal disclosure).
#[derive(Clone, Debug, Serialize)]
pub(super) struct LiveTool {
    pub call_id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub status: &'static str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
    pub started_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub activities: Vec<ToolActivity>,
}

/// Live step trace within a running task occurrence.
#[derive(Clone, Debug, Serialize)]
pub(super) struct LiveStep {
    pub step: usize,
    pub status: &'static str,
    pub started_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub llm_duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub compacted: bool,
    pub tools: Vec<LiveTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Snapshot of an active task run included in the Desktop `tasks` RPC response.
#[derive(Clone, Debug, Serialize)]
pub(super) struct ActiveRunSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub started_at: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub resumed: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub delivering: bool,
    pub waiting_approval: bool,
    pub pending_approvals: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    pub steps: Vec<LiveStep>,
}

/// Full metadata + live progress for an active task run.
pub(super) struct ActiveTaskSnapshot {
    pub info: TaskRunInfo,
    pub active_run: ActiveRunSnapshot,
}

struct OpenStep {
    index: usize,
    started: Instant,
    llm_started: Option<Instant>,
    remaining_tools: usize,
    tool_starts: HashMap<String, Instant>,
}

struct ActiveRun {
    info: TaskRunInfo,
    run_id: Option<String>,
    started_at: u64,
    delivering: bool,
    waiting_approval: bool,
    blocking_approvals: usize,
    pending_approvals: usize,
    usage: Usage,
    steps: Vec<LiveStep>,
    open_step: Option<OpenStep>,
    next_activity_id: u64,
}

impl ActiveRun {
    fn snapshot(&self) -> ActiveTaskSnapshot {
        ActiveTaskSnapshot {
            info: self.info.clone(),
            active_run: ActiveRunSnapshot {
                run_id: self.run_id.clone(),
                started_at: self.started_at,
                resumed: self.info.resumed,
                delivering: self.delivering,
                waiting_approval: self.waiting_approval,
                pending_approvals: self.pending_approvals,
                usage: (self.usage != Usage::default()).then_some(self.usage),
                steps: self.steps.clone(),
            },
        }
    }

    fn close_step(&mut self, status: &'static str, error: Option<String>) -> Option<Value> {
        let open = self.open_step.take()?;
        let at = now();
        let duration_ms = elapsed_ms(open.started);
        let (step_number, llm_duration_ms, usage, step_error) = {
            let step = self.steps.get_mut(open.index)?;
            step.status = status;
            step.finished_at = Some(at);
            step.duration_ms = Some(duration_ms);
            if let Some(error) = error {
                step.error = Some(error);
            }
            if status == "interrupted" {
                for tool in &mut step.tools {
                    if tool.status == "running" {
                        tool.status = "interrupted";
                        tool.finished_at = Some(at);
                        tool.duration_ms =
                            open.tool_starts.get(&tool.call_id).copied().map(elapsed_ms);
                        close_running_activities(&mut tool.activities, at, "interrupted", false);
                    }
                }
            }
            (
                step.step,
                step.llm_duration_ms,
                step.usage,
                step.error.clone(),
            )
        };
        if status == "interrupted" {
            self.recompute_waiting();
        }
        let mut frame = json!({
            "event": "task_step_finished",
            "task": self.info.id,
            "run_id": self.run_id,
            "step": step_number,
            "at": at,
            "duration_ms": duration_ms,
            "status": status,
        });
        if let Some(ms) = llm_duration_ms {
            frame["llm_duration_ms"] = json!(ms);
        }
        if let Some(usage) = usage {
            frame["usage"] = json!(usage);
        }
        if let Some(error) = step_error {
            frame["error"] = json!(error);
        }
        Some(frame)
    }

    fn recompute_waiting(&mut self) {
        let claude_waiting = self.steps.iter().any(|step| {
            step.tools.iter().any(|tool| {
                tool.status == "running"
                    && tool
                        .activities
                        .iter()
                        .any(|item| item.status == "waiting_approval")
            })
        });
        self.waiting_approval = self.blocking_approvals > 0 || claude_waiting;
    }
}

/// Drop-safe guard that marks a task occurrence as genuinely blocked waiting for owner input.
pub(super) struct BlockingApprovalGuard {
    tracker: TaskTracker,
    task_id: u64,
}

impl Drop for BlockingApprovalGuard {
    fn drop(&mut self) {
        self.tracker.adjust_blocking_approval(self.task_id, -1);
    }
}

#[derive(Default)]
struct State {
    desktop: Option<Desktop>,
    seq: u64,
    end_version: u64,
    active: HashMap<u64, ActiveRun>,
    latest_reply: HashMap<u64, u64>,
    latest_reply_order: VecDeque<u64>,
    pending_counts: HashMap<u64, usize>,
}

impl State {
    /// Allocate the next sequence number and enqueue `frame` onto the Desktop channel while the
    /// tracker lock is held, ensuring wire order matches `seq` order and snapshot barriers.
    fn emit(&mut self, mut frame: Value) {
        self.seq = self.seq.saturating_add(1);
        frame["seq"] = json!(self.seq);
        if let Some(desktop) = &self.desktop {
            let _ = desktop.emit(frame);
        }
    }

    fn record_latest_reply(&mut self, task_id: u64, reply_id: u64) {
        self.latest_reply.insert(task_id, reply_id);
        self.latest_reply_order.retain(|&id| id != task_id);
        self.latest_reply_order.push_back(task_id);
        while self.latest_reply_order.len() > MAX_LATEST_REPLIES {
            if let Some(oldest) = self.latest_reply_order.pop_front() {
                self.latest_reply.remove(&oldest);
            }
        }
    }

    fn remove_latest_reply(&mut self, task_id: u64) {
        if self.latest_reply.remove(&task_id).is_some() {
            self.latest_reply_order.retain(|&id| id != task_id);
        }
    }
}

/// Process-wide tracker for live task step execution and Desktop event emission.
#[derive(Clone, Default)]
pub(super) struct TaskTracker(Arc<Mutex<State>>);

impl TaskTracker {
    /// Attach the Desktop event stream. When unset (CLI / Telegram-only hosts), no frames are emitted.
    pub(super) fn attach_desktop(&self, desktop: Desktop) {
        self.0.lock().unwrap().desktop = Some(desktop);
    }

    /// Monotonic counter incremented each time a task occurrence ends.
    pub(super) fn end_version(&self) -> u64 {
        self.0.lock().unwrap().end_version
    }

    /// Take an atomic `(seq, active_runs)` snapshot and enqueue the Desktop `tasks` RPC response
    /// while holding the tracker lock so every event with `seq <= snapshot_seq` precedes the
    /// response frame and every event with `seq > snapshot_seq` follows it on the wire.
    ///
    /// When `force` is `false` and `end_version` advanced since `expected_end_version`, returns
    /// `false` without responding so the caller can re-read disk state before emitting.
    pub(super) fn try_emit_tasks_snapshot<F>(
        &self,
        desktop: &Desktop,
        request_id: u64,
        expected_end_version: u64,
        force: bool,
        build: F,
    ) -> bool
    where
        F: FnOnce(u64, HashMap<u64, ActiveTaskSnapshot>) -> Value,
    {
        let state = self.0.lock().unwrap();
        if !force && state.end_version != expected_end_version {
            return false;
        }
        let active = state
            .active
            .iter()
            .map(|(&id, run)| (id, run.snapshot()))
            .collect();
        let payload = build(state.seq, active);
        desktop.respond(request_id, Ok(payload));
        true
    }

    #[cfg(test)]
    pub(super) fn emit_tasks_snapshot<F>(&self, desktop: &Desktop, request_id: u64, build: F)
    where
        F: FnOnce(u64, HashMap<u64, ActiveTaskSnapshot>) -> Value,
    {
        let _ = self.try_emit_tasks_snapshot(desktop, request_id, 0, true, build);
    }

    /// Return the latest persisted `task_reply` entry ID for `task_id`, if recorded in this process.
    pub(super) fn latest_reply(&self, task_id: u64) -> Option<u64> {
        self.0.lock().unwrap().latest_reply.get(&task_id).copied()
    }

    /// Mark `task_id` as blocked on a synchronous owner approval or question until the guard drops.
    pub(super) fn enter_blocking_approval(&self, task_id: u64) -> BlockingApprovalGuard {
        self.adjust_blocking_approval(task_id, 1);
        BlockingApprovalGuard {
            tracker: self.clone(),
            task_id,
        }
    }

    fn adjust_blocking_approval(&self, task_id: u64, delta: isize) {
        let mut state = self.0.lock().unwrap();
        let Some(run) = state.active.get_mut(&task_id) else {
            return;
        };
        let prev = run.waiting_approval;
        run.blocking_approvals = run.blocking_approvals.saturating_add_signed(delta);
        run.recompute_waiting();
        if run.waiting_approval == prev {
            return;
        }
        let frame = json!({
            "event": "task_approval",
            "task": task_id,
            "run_id": run.run_id,
            "waiting_approval": run.waiting_approval,
            "pending_approvals": run.pending_approvals,
        });
        state.emit(frame);
    }

    /// Update the count of open non-blocking deferred approvals for `task_id`.
    pub(super) fn set_pending_approvals(&self, task_id: u64, count: usize) {
        let mut state = self.0.lock().unwrap();
        if count == 0 {
            state.pending_counts.remove(&task_id);
        } else {
            state.pending_counts.insert(task_id, count);
        }
        let Some(run) = state.active.get_mut(&task_id) else {
            return;
        };
        if run.pending_approvals == count {
            return;
        }
        run.pending_approvals = count;
        let frame = json!({
            "event": "task_approval",
            "task": task_id,
            "run_id": run.run_id,
            "waiting_approval": run.waiting_approval,
            "pending_approvals": count,
        });
        state.emit(frame);
    }

    fn on_run_event(&self, task_id: u64, event: RunEvent) {
        let mut state = self.0.lock().unwrap();
        match event {
            RunEvent::ToolStart(call) => {
                let at = now();
                let summary = summarize_task_tool(&call.name, &call.arguments);
                let (run_id, step_number) = {
                    let Some(run) = state.active.get_mut(&task_id) else {
                        return;
                    };
                    let Some(open) = run.open_step.as_mut() else {
                        return;
                    };
                    open.tool_starts.insert(call.id.clone(), Instant::now());
                    let step = &mut run.steps[open.index];
                    step.tools.push(LiveTool {
                        call_id: call.id.clone(),
                        name: call.name.clone(),
                        summary: summary.clone(),
                        status: "running",
                        is_error: false,
                        started_at: at,
                        finished_at: None,
                        duration_ms: None,
                        session_id: None,
                        context_tokens: None,
                        activities: Vec::new(),
                    });
                    (run.run_id.clone(), step.step)
                };
                let mut frame = json!({
                    "event": "task_tool_started",
                    "task": task_id,
                    "run_id": run_id,
                    "step": step_number,
                    "call_id": call.id,
                    "name": call.name,
                    "at": at,
                });
                if let Some(summary) = summary {
                    frame["summary"] = json!(summary);
                }
                state.emit(frame);
            }
            RunEvent::ToolEnd(result) => {
                let at = now();
                let (run_id, step_number, duration, closed_activities, waiting_change, close_step) = {
                    let Some(run) = state.active.get_mut(&task_id) else {
                        return;
                    };
                    let prev_waiting = run.waiting_approval;
                    let Some(open) = run.open_step.as_mut() else {
                        return;
                    };
                    let duration = open.tool_starts.remove(&result.call_id).map(elapsed_ms);
                    let step = &mut run.steps[open.index];
                    let step_number = step.step;
                    let mut closed_activities = None;
                    if let Some(tool) = step
                        .tools
                        .iter_mut()
                        .rev()
                        .find(|tool| tool.call_id == result.call_id)
                    {
                        tool.status = if result.is_error { "error" } else { "done" };
                        tool.is_error = result.is_error;
                        tool.finished_at = Some(at);
                        tool.duration_ms = duration;
                        if close_running_activities(
                            &mut tool.activities,
                            at,
                            if result.is_error { "error" } else { "done" },
                            result.is_error,
                        ) {
                            closed_activities = Some(tool.activities.clone());
                        }
                    }
                    if open.remaining_tools > 0 {
                        open.remaining_tools -= 1;
                    }
                    let should_close = open.remaining_tools == 0;
                    run.recompute_waiting();
                    let waiting_change = (run.waiting_approval != prev_waiting)
                        .then_some((run.waiting_approval, run.pending_approvals));
                    (
                        run.run_id.clone(),
                        step_number,
                        duration,
                        closed_activities,
                        waiting_change,
                        should_close,
                    )
                };
                let mut frame = json!({
                    "event": "task_tool_finished",
                    "task": task_id,
                    "run_id": run_id,
                    "step": step_number,
                    "call_id": result.call_id,
                    "name": result.name,
                    "is_error": result.is_error,
                    "at": at,
                });
                if let Some(ms) = duration {
                    frame["duration_ms"] = json!(ms);
                }
                if let Some(activities) = closed_activities {
                    frame["activities"] = json!(activities);
                }
                state.emit(frame);
                if let Some((waiting_approval, pending_approvals)) = waiting_change {
                    state.emit(json!({
                        "event": "task_approval",
                        "task": task_id,
                        "run_id": run_id,
                        "waiting_approval": waiting_approval,
                        "pending_approvals": pending_approvals,
                    }));
                }
                if close_step
                    && let Some(step_frame) = state
                        .active
                        .get_mut(&task_id)
                        .and_then(|run| run.close_step("done", None))
                {
                    state.emit(step_frame);
                }
            }
            RunEvent::Text(_) | RunEvent::Reasoning(_) | RunEvent::Reset => (),
        }
    }
}

impl TaskObserver for TaskTracker {
    fn on_start(&self, info: &TaskRunInfo) -> Option<Box<dyn FnMut(RunEvent) + Send>> {
        {
            let mut state = self.0.lock().unwrap();
            let started_at = now();
            let pending_approvals = state.pending_counts.get(&info.id).copied().unwrap_or(0);
            state.active.insert(
                info.id,
                ActiveRun {
                    info: info.clone(),
                    run_id: None,
                    started_at,
                    delivering: false,
                    waiting_approval: false,
                    blocking_approvals: 0,
                    pending_approvals,
                    usage: Usage::default(),
                    steps: Vec::new(),
                    open_step: None,
                    next_activity_id: 0,
                },
            );
            state.emit(json!({
                "event": "task_started",
                "task": info.id,
                "run_id": Value::Null,
                "origin": info.origin,
                "prompt": info.prompt,
                "start": info.start,
                "every_minutes": info.every_minutes.map(NonZeroU64::get),
                "created": info.created,
                "next": info.next,
                "cancellable": info.cancellable,
                "resumed": info.resumed,
                "started_at": started_at,
                "pending_approvals": pending_approvals,
            }));
        }
        let tracker = self.clone();
        let id = info.id;
        Some(Box::new(move |event| tracker.on_run_event(id, event)))
    }

    fn on_reply(&self, id: u64, reply_id: u64) {
        let mut state = self.0.lock().unwrap();
        state.record_latest_reply(id, reply_id);
        let phase_frame = state.active.get_mut(&id).and_then(|run| {
            if run.delivering {
                return None;
            }
            run.delivering = true;
            Some(json!({
                "event": "task_phase",
                "task": id,
                "run_id": run.run_id,
                "phase": "delivering",
                "at": now(),
            }))
        });
        if let Some(frame) = phase_frame {
            state.emit(frame);
        }
    }

    fn on_end(&self, id: u64, outcome: TaskOutcome) {
        let mut state = self.0.lock().unwrap();
        state.end_version = state.end_version.saturating_add(1);
        state.remove_latest_reply(id);
        let Some(mut run) = state.active.remove(&id) else {
            return;
        };
        let (outcome_name, step_status, error, retry) = match outcome {
            TaskOutcome::Completed => ("completed", "done", None, None),
            TaskOutcome::Failed(error) => ("failed", "error", sanitize_error_summary(&error), None),
            TaskOutcome::Retrying(retry) => {
                let retry = sanitize_task_retry(retry);
                ("retrying", "error", Some(retry.error.clone()), Some(retry))
            }
            TaskOutcome::Cancelled => ("cancelled", "interrupted", None, None),
            TaskOutcome::Interrupted => ("interrupted", "interrupted", None, None),
        };
        if let Some(step_frame) = run.close_step(step_status, error.clone()) {
            state.emit(step_frame);
        }
        let mut frame = json!({
            "event": "task_finished",
            "task": id,
            "run_id": run.run_id,
            "outcome": outcome_name,
            "at": now(),
        });
        if let Some(error) = error {
            frame["error"] = json!(error);
        }
        if let Some(retry) = retry {
            frame["retry"] = json!(retry);
        }
        state.emit(frame);
    }
}

#[async_trait]
impl Hook for TaskTracker {
    async fn on_run_start(&self, run: &RunContext, _input: &str) -> Result<(), BoxError> {
        let Some(id) = task_id(run) else {
            return Ok(());
        };
        let mut state = self.0.lock().unwrap();
        if let Some(active) = state.active.get_mut(&id) {
            active.run_id = Some(run.run_id.clone());
        }
        Ok(())
    }

    async fn on_step_start(&self, run: &RunContext) -> Result<(), BoxError> {
        let Some(id) = task_id(run) else {
            return Ok(());
        };
        // The compactor hook runs before TaskTracker, matching TurnDelivery::on_step_start.
        let compacted = run.tape.entries().await.is_ok_and(|entries| {
            entries
                .iter()
                .rev()
                .take_while(|entry| !matches!(entry.kind, EntryKind::Message(Message::Assistant(_))))
                .any(|entry| {
                    entry.meta["run_id"] == run.run_id
                        && matches!(&entry.kind, EntryKind::Anchor { name, .. } if name == "compact")
                })
        });
        let mut state = self.0.lock().unwrap();
        let closed = state.active.get_mut(&id).and_then(|active| {
            if active.run_id.as_deref() != Some(run.run_id.as_str()) {
                return None;
            }
            active.close_step("done", None)
        });
        if let Some(step_frame) = closed {
            state.emit(step_frame);
        }
        let at = now();
        let started = {
            let Some(active) = state.active.get_mut(&id) else {
                return Ok(());
            };
            if active.run_id.as_deref() != Some(run.run_id.as_str()) {
                return Ok(());
            }
            let index = active.steps.len();
            active.steps.push(LiveStep {
                step: run.step,
                status: "running",
                started_at: at,
                finished_at: None,
                duration_ms: None,
                llm_duration_ms: None,
                usage: None,
                compacted,
                tools: Vec::new(),
                error: None,
            });
            active.open_step = Some(OpenStep {
                index,
                started: Instant::now(),
                llm_started: None,
                remaining_tools: 0,
                tool_starts: HashMap::new(),
            });
            true
        };
        if started {
            let mut frame = json!({
                "event": "task_step_started",
                "task": id,
                "run_id": run.run_id,
                "step": run.step,
                "at": at,
            });
            if compacted {
                frame["compacted"] = json!(true);
            }
            state.emit(frame);
        }
        Ok(())
    }

    async fn before_llm_call(
        &self,
        run: &RunContext,
        _request: &mut LlmRequest,
    ) -> Result<Option<String>, BoxError> {
        let Some(id) = task_id(run) else {
            return Ok(None);
        };
        let mut state = self.0.lock().unwrap();
        if let Some(active) = state
            .active
            .get_mut(&id)
            .filter(|active| active.run_id.as_deref() == Some(run.run_id.as_str()))
            && let Some(open) = active.open_step.as_mut()
        {
            open.llm_started = Some(Instant::now());
        }
        Ok(None)
    }

    async fn after_llm_call(
        &self,
        run: &RunContext,
        _request: &LlmRequest,
        response: &LlmResponse,
    ) -> Result<(), BoxError> {
        let Some(id) = task_id(run) else {
            return Ok(());
        };
        let has_tools = !response.message.tool_calls.is_empty();
        let usage = (response.usage != Usage::default()).then_some(response.usage);

        let mut state = self.0.lock().unwrap();
        let (step_number, llm_duration_ms) = {
            let Some(active) = state.active.get_mut(&id) else {
                return Ok(());
            };
            if active.run_id.as_deref() != Some(run.run_id.as_str()) {
                return Ok(());
            }
            let Some(open) = active.open_step.as_mut() else {
                return Ok(());
            };
            let llm_duration_ms = open.llm_started.map(elapsed_ms);
            open.remaining_tools = response.message.tool_calls.len();
            if let Some(usage) = usage {
                active.usage.input_tokens =
                    active.usage.input_tokens.saturating_add(usage.input_tokens);
                active.usage.output_tokens = active
                    .usage
                    .output_tokens
                    .saturating_add(usage.output_tokens);
            }
            let step = &mut active.steps[open.index];
            step.llm_duration_ms = llm_duration_ms;
            step.usage = usage;
            (step.step, llm_duration_ms)
        };
        if has_tools {
            let mut frame = json!({
                "event": "task_step_updated",
                "task": id,
                "run_id": run.run_id,
                "step": step_number,
            });
            if let Some(ms) = llm_duration_ms {
                frame["llm_duration_ms"] = json!(ms);
            }
            if let Some(usage) = usage {
                frame["usage"] = json!(usage);
            }
            state.emit(frame);
        } else if let Some(step_frame) = state
            .active
            .get_mut(&id)
            .and_then(|active| active.close_step("done", None))
        {
            state.emit(step_frame);
        }
        Ok(())
    }

    async fn on_run_end(
        &self,
        run: &RunContext,
        outcome: Result<&RunOutput, &Error>,
    ) -> Result<(), BoxError> {
        let Some(id) = task_id(run) else {
            return Ok(());
        };
        let mut state = self.0.lock().unwrap();
        let (status, error) = match outcome {
            Ok(_) => ("done", None),
            Err(error) => {
                let status = error.model_error().and_then(|error| error.status());
                ("error", model_error_summary(status, &error.to_string()))
            }
        };
        let step_frame = state
            .active
            .get_mut(&id)
            .filter(|active| active.run_id.as_deref() == Some(run.run_id.as_str()))
            .and_then(|active| active.close_step(status, error));
        if let Some(frame) = step_frame {
            state.emit(frame);
        }
        Ok(())
    }
}

impl cortana_codex::Observer for TaskTracker {
    fn on_activity(&self, ctx: &ToolContext, activity: cortana_codex::Activity) {
        use cortana_codex::{Activity, WaitOutcome as Outcome};
        let activity = match activity {
            Activity::Session { session_id } => ClaudeActivity::Session { session_id },
            Activity::ContextTokens { tokens } => ClaudeActivity::ContextTokens { tokens },
            Activity::Tool {
                id,
                done: true,
                is_error,
                ..
            } => ClaudeActivity::ToolFinished {
                tool_id: id,
                is_error,
            },
            Activity::Tool {
                id, name, summary, ..
            } => ClaudeActivity::ToolStarted {
                tool_id: id,
                name,
                summary: (!summary.is_empty()).then_some(summary),
            },
            Activity::WaitingOwner {
                tool_id,
                tool,
                summary,
            } => ClaudeActivity::WaitingOwner {
                tool_id,
                tool,
                summary,
            },
            Activity::Resumed { tool_id, outcome } => ClaudeActivity::Resumed {
                tool_id,
                outcome: match outcome {
                    Outcome::Allowed => WaitOutcome::Allowed,
                    Outcome::Denied => WaitOutcome::Denied,
                    Outcome::Interrupted => WaitOutcome::Interrupted,
                },
            },
        };
        ClaudeObserver::on_activity(self, ctx, activity);
    }
}

impl ClaudeObserver for TaskTracker {
    fn on_activity(&self, ctx: &ToolContext, activity: ClaudeActivity) {
        let Some(id) = task_id(&ctx.run) else {
            return;
        };
        let mut state = self.0.lock().unwrap();
        let updated = {
            let Some(active) = state.active.get_mut(&id) else {
                return;
            };
            if active.run_id.as_deref() != Some(ctx.run.run_id.as_str()) {
                return;
            }
            let at = now();
            let next_id = |counter: &mut u64, prefix: &str| {
                *counter = counter.saturating_add(1);
                format!("{prefix}-{}", *counter)
            };
            let mut found = None;
            for step in active.steps.iter_mut().rev() {
                if let Some(tool) = step
                    .tools
                    .iter_mut()
                    .rev()
                    .find(|tool| tool.call_id == ctx.call.id)
                {
                    let mut changed = false;
                    let mut activities_changed = false;
                    match activity {
                        ClaudeActivity::Session { session_id } => {
                            if tool.session_id.as_deref() != Some(session_id.as_str()) {
                                tool.session_id = Some(session_id);
                                changed = true;
                            }
                        }
                        ClaudeActivity::ContextTokens { tokens } => {
                            if tokens > 0 && tool.context_tokens != Some(tokens) {
                                tool.context_tokens = Some(tokens);
                                changed = true;
                            }
                        }
                        ClaudeActivity::ToolStarted {
                            tool_id,
                            name,
                            summary,
                        } => {
                            if !tool_id.is_empty()
                                && let Some(existing) = tool
                                    .activities
                                    .iter_mut()
                                    .rev()
                                    .find(|item| item.kind == "tool" && item.id == tool_id)
                            {
                                existing.name = name;
                                if summary.is_some() {
                                    existing.summary = summary;
                                }
                            } else {
                                let item_id = if tool_id.is_empty() {
                                    next_id(&mut active.next_activity_id, "tool")
                                } else {
                                    tool_id
                                };
                                tool.activities.push(ToolActivity {
                                    id: item_id,
                                    kind: "tool",
                                    name,
                                    summary,
                                    status: "running",
                                    started_at: at,
                                    finished_at: None,
                                    duration_ms: None,
                                    is_error: false,
                                });
                                trim_activities(&mut tool.activities);
                            }
                            changed = true;
                            activities_changed = true;
                        }
                        ClaudeActivity::ToolFinished { tool_id, is_error } => {
                            if !tool_id.is_empty()
                                && let Some(item) = tool
                                    .activities
                                    .iter_mut()
                                    .rev()
                                    .find(|item| item.kind == "tool" && item.id == tool_id)
                            {
                                if item.status == "denied" && is_error {
                                    // Preserve explicit owner denial over generic error.
                                    item.is_error = true;
                                } else {
                                    item.status = if is_error { "error" } else { "done" };
                                    item.is_error = is_error;
                                    item.finished_at = Some(at);
                                    item.duration_ms = Some(at.saturating_sub(item.started_at));
                                }
                                changed = true;
                                activities_changed = true;
                            }
                        }
                        ClaudeActivity::WaitingOwner {
                            tool_id,
                            tool: wait_tool,
                            summary,
                        } => {
                            let correlated = tool_id
                                .as_deref()
                                .filter(|tid| !tid.is_empty())
                                .and_then(|tid| {
                                    tool.activities
                                        .iter_mut()
                                        .rev()
                                        .find(|item| item.kind == "tool" && item.id == tid)
                                });
                            if let Some(existing) = correlated {
                                existing.status = "waiting_approval";
                                if summary.is_some() {
                                    existing.summary = summary;
                                }
                            } else {
                                let wait_id =
                                    tool_id.filter(|tid| !tid.is_empty()).unwrap_or_else(|| {
                                        next_id(&mut active.next_activity_id, "wait")
                                    });
                                tool.activities.push(ToolActivity {
                                    id: wait_id,
                                    kind: "approval",
                                    name: wait_tool,
                                    summary,
                                    status: "waiting_approval",
                                    started_at: at,
                                    finished_at: None,
                                    duration_ms: None,
                                    is_error: false,
                                });
                                trim_activities(&mut tool.activities);
                            }
                            changed = true;
                            activities_changed = true;
                        }
                        ClaudeActivity::Resumed { tool_id, outcome } => {
                            let mut matched = false;
                            if let Some(tid) = tool_id.as_deref().filter(|tid| !tid.is_empty())
                                && let Some(item) = tool.activities.iter_mut().rev().find(|item| {
                                    item.id == tid && item.status == "waiting_approval"
                                })
                            {
                                resolve_waiting_activity(item, outcome, at);
                                matched = true;
                            }
                            if !matched {
                                for item in tool.activities.iter_mut().rev() {
                                    if item.status == "waiting_approval" {
                                        resolve_waiting_activity(item, outcome, at);
                                        matched = true;
                                    }
                                }
                            }
                            if matched {
                                changed = true;
                                activities_changed = true;
                            }
                        }
                    }
                    if changed {
                        found = Some((
                            step.step,
                            tool.session_id.clone(),
                            tool.context_tokens,
                            activities_changed.then(|| tool.activities.clone()),
                        ));
                    }
                    break;
                }
            }
            let Some((step_number, session_id, context_tokens, activities)) = found else {
                return;
            };
            active.recompute_waiting();
            (
                active.run_id.clone(),
                step_number,
                active.waiting_approval,
                session_id,
                context_tokens,
                activities,
            )
        };
        let (run_id, step_number, waiting_approval, session_id, context_tokens, activities) =
            updated;
        let mut frame = json!({
            "event": "task_tool_activity",
            "task": id,
            "run_id": run_id,
            "step": step_number,
            "call_id": ctx.call.id,
            "waiting_approval": waiting_approval,
        });
        if let Some(activities) = activities {
            frame["activities"] = json!(activities);
        }
        if let Some(session_id) = session_id {
            frame["session_id"] = json!(session_id);
        }
        if let Some(tokens) = context_tokens {
            frame["context_tokens"] = json!(tokens);
        }
        state.emit(frame);
    }
}

fn resolve_waiting_activity(item: &mut ToolActivity, outcome: WaitOutcome, at: u64) {
    match outcome {
        WaitOutcome::Allowed => {
            if item.kind == "tool" {
                item.status = "running";
            } else {
                item.status = "done";
                item.finished_at = Some(at);
                item.duration_ms = Some(at.saturating_sub(item.started_at));
            }
        }
        WaitOutcome::Denied => {
            item.status = "denied";
            item.is_error = true;
            item.finished_at = Some(at);
            item.duration_ms = Some(at.saturating_sub(item.started_at));
        }
        WaitOutcome::Interrupted => {
            item.status = "interrupted";
            item.is_error = false;
            item.finished_at = Some(at);
            item.duration_ms = Some(at.saturating_sub(item.started_at));
        }
    }
}

fn close_running_activities(
    activities: &mut [ToolActivity],
    at: u64,
    terminal_status: &'static str,
    is_error: bool,
) -> bool {
    let mut changed = false;
    for item in activities {
        match item.status {
            "running" => {
                item.status = terminal_status;
                item.is_error = is_error;
                item.finished_at = Some(at);
                item.duration_ms = Some(at.saturating_sub(item.started_at));
                changed = true;
            }
            "waiting_approval" => {
                item.status = "interrupted";
                item.is_error = false;
                item.finished_at = Some(at);
                item.duration_ms = Some(at.saturating_sub(item.started_at));
                changed = true;
            }
            _ => (),
        }
    }
    changed
}

fn trim_activities(activities: &mut Vec<ToolActivity>) {
    while activities.len() > MAX_TOOL_ACTIVITIES {
        if let Some(index) = activities
            .iter()
            .position(|item| !matches!(item.status, "running" | "waiting_approval"))
        {
            activities.remove(index);
        } else {
            activities.remove(0);
        }
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

/// Produce an allowlist-only target summary for a task tool invocation.
///
/// Only strictly structural fields (validated paths, allowlisted command skeleton, validated
/// server/tool identifiers, HTTP(S) origin-only URLs, working directory/session ID, numeric
/// schedule fields) are surfaced. Raw commands, prompts, file contents, diffs, queries, headers,
/// arbitrary tool arguments, free text, and internal topic tape names are never disclosed.
pub(super) fn summarize_task_tool(name: &str, args: &Value) -> Option<String> {
    let field = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    match name {
        "shell" => field("command").and_then(summarize_shell_command),
        "claude_code" | "codex" | "codex_sessions" | "dsh" | "dsh_sessions" => {
            field("cwd").and_then(sanitize_shown_path).or_else(|| {
                field("session")
                    .and_then(sanitize_identifier)
                    .map(|id| format!("session {id}"))
            })
        }
        "layerfs_workspace" => {
            let action = match field("action")? {
                a @ ("status" | "create" | "baseline_commit" | "fork" | "snapshot" | "restore"
                | "diff" | "deliver" | "recover" | "cleanup") => a,
                _ => return None,
            };
            let target = field("workspace")
                .and_then(sanitize_identifier)
                .map(str::to_owned)
                .or_else(|| {
                    field("project")
                        .and_then(sanitize_identifier)
                        .map(str::to_owned)
                })
                .or_else(|| field("source").and_then(sanitize_shown_path));
            let text = match target {
                Some(t) => format!("{action} {t}"),
                None => action.to_owned(),
            };
            Some(clip_single_line(&text, SUMMARY_CHARS))
        }
        "file_read" | "file_write" | "file_edit" | "send_file" => {
            field("path").and_then(sanitize_shown_path)
        }
        "memory" => {
            let cmd = match field("command")? {
                cmd @ ("view" | "create" | "str_replace" | "insert" | "delete" | "rename") => cmd,
                _ => return None,
            };
            let target = match cmd {
                "rename" => match (
                    field("old_path").and_then(sanitize_path),
                    field("new_path").and_then(sanitize_path),
                ) {
                    (Some(old), Some(new)) => format!("{cmd} {old} → {new}"),
                    _ => cmd.to_owned(),
                },
                _ => match field("path").and_then(sanitize_path) {
                    Some(path) => format!("{cmd} {path}"),
                    None => cmd.to_owned(),
                },
            };
            Some(clip_single_line(&target, SUMMARY_CHARS))
        }
        "skill" => {
            let skill_name = field("name").and_then(sanitize_identifier)?;
            let text = match field("path").and_then(sanitize_path) {
                Some(path) => format!("{skill_name}: {path}"),
                None => skill_name.to_owned(),
            };
            Some(clip_single_line(&text, SUMMARY_CHARS))
        }
        "mcp_call" => {
            let server = field("server").and_then(sanitize_identifier)?;
            let tool = field("tool").and_then(sanitize_identifier)?;
            Some(clip_single_line(&format!("{server}/{tool}"), SUMMARY_CHARS))
        }
        "mcp_read" => {
            let server = field("server").and_then(sanitize_identifier)?;
            let text = match field("uri").and_then(origin_only_url) {
                Some(origin) => format!("{server} · {origin}"),
                None => server.to_owned(),
            };
            Some(clip_single_line(&text, SUMMARY_CHARS))
        }
        "mcp_search" => field("server")
            .and_then(sanitize_identifier)
            .map(str::to_owned),
        "task_cancel" => args
            .get("id")
            .and_then(Value::as_u64)
            .map(|id| format!("#{id}")),
        "task_create" => {
            if let Some(every) = args.get("every_minutes").and_then(Value::as_u64) {
                Some(format!("每 {every} 分钟"))
            } else if let Some(delay) = args.get("delay_minutes").and_then(Value::as_u64) {
                Some(format!("{delay} 分钟后"))
            } else if let Some(at) = field("at").filter(|value| is_local_timestamp(value)) {
                Some(at.to_owned())
            } else {
                Some("后台任务".to_owned())
            }
        }
        _ => None,
    }
}

pub(super) fn sanitize_task_retry(mut retry: TaskRetryInfo) -> TaskRetryInfo {
    retry.error = model_error_summary(retry.status, &retry.error)
        .unwrap_or_else(|| "模型调用失败".to_owned());
    retry
}

fn model_error_summary(status: Option<u16>, raw: &str) -> Option<String> {
    status
        .filter(|code| (400..=599).contains(code))
        .map(http_error_summary)
        .or_else(|| sanitize_error_summary(raw))
}

fn http_error_summary(code: u16) -> String {
    match code {
        401 | 403 => format!("接口认证或权限失败（HTTP {code}）"),
        404 => "接口或资源未找到（HTTP 404）".to_owned(),
        408 | 504 => format!("上游请求超时（HTTP {code}）"),
        413 => "请求内容过大（HTTP 413）".to_owned(),
        429 => "接口请求过于频繁（HTTP 429）".to_owned(),
        500..=599 => format!("上游服务错误（HTTP {code}）"),
        _ => format!("接口请求失败（HTTP {code}）"),
    }
}

/// Classify a task failure string into a closed set of fixed diagnostic categories.
///
/// Arbitrary free text from upstream HTTP bodies, headers, URLs, JSON payloads, or exception
/// messages is NEVER copied into the returned summary; at most a validated HTTP status code
/// (`400..=599`) or step limit integer is formatted into a fixed template.
pub(super) fn sanitize_error_summary(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("maximum steps exceeded") {
        return Some(match parse_step_limit(&lower) {
            Some(limit) => format!("达到最大步数限制（{limit} 步）"),
            None => "达到最大步数限制".to_owned(),
        });
    }
    if let Some(code) = extract_http_status(&lower) {
        return Some(http_error_summary(code));
    }
    if lower.contains("context length")
        || lower.contains("maximum context")
        || lower.contains("context_length_exceeded")
        || lower.contains("too many tokens")
    {
        return Some("上下文超出模型限制".to_owned());
    }
    if lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
        || lower.contains("insufficient_quota")
        || lower.contains("quota")
    {
        return Some("接口触发限流或额度不足".to_owned());
    }
    if lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("invalid api key")
        || lower.contains("invalid_api_key")
        || lower.contains("authentication")
        || lower.contains("not logged in")
    {
        return Some("接口认证或权限失败".to_owned());
    }
    if lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("deadline elapsed")
    {
        return Some("请求超时".to_owned());
    }
    if lower.contains("connection refused")
        || lower.contains("connection reset")
        || lower.contains("dns error")
        || lower.contains("error sending request")
        || lower.contains("connect error")
        || lower.contains("broken pipe")
        || lower.contains("network")
    {
        return Some("网络连接失败".to_owned());
    }
    if lower.contains("cancelled") || lower.contains("canceled") || lower.contains("interrupted") {
        return Some("执行已取消或中断".to_owned());
    }
    if lower.starts_with("tape store failed") {
        return Some("记录存储读写失败".to_owned());
    }
    if lower.starts_with("tool source failed") {
        return Some("工具加载失败".to_owned());
    }
    if lower.starts_with("hook ") && lower.contains(" failed") {
        return Some("内部执行钩子失败".to_owned());
    }
    if lower.starts_with("model call failed") {
        return Some("模型调用失败".to_owned());
    }
    Some("任务执行失败".to_owned())
}

fn parse_step_limit(lower: &str) -> Option<usize> {
    let idx = lower.find("limit ")?;
    let digits: String = lower[idx + 6..]
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    if digits.is_empty() || digits.len() > 6 {
        return None;
    }
    digits.parse().ok()
}

fn extract_http_status(lower: &str) -> Option<u16> {
    let bytes = lower.as_bytes();
    for marker in ["http ", "http/1.1 ", "http/2 ", "status ", "status="] {
        let mut offset = 0;
        while let Some(pos) = lower[offset..].find(marker) {
            let start = offset + pos + marker.len();
            let rest = &lower[start..];
            if rest.len() >= 3
                && rest.as_bytes()[..3].iter().all(u8::is_ascii_digit)
                && !rest
                    .as_bytes()
                    .get(3)
                    .is_some_and(u8::is_ascii_alphanumeric)
                && let Ok(code) = rest[..3].parse::<u16>()
                && (400..=599).contains(&code)
            {
                return Some(code);
            }
            // Handle reqwest style: "HTTP status server error (502 Bad Gateway)"
            if marker == "status "
                && let Some(paren) = rest.find('(')
                && paren <= 24
            {
                let inner = &rest[paren + 1..];
                if inner.len() >= 3
                    && inner.as_bytes()[..3].iter().all(u8::is_ascii_digit)
                    && !inner
                        .as_bytes()
                        .get(3)
                        .is_some_and(u8::is_ascii_alphanumeric)
                    && let Ok(code) = inner[..3].parse::<u16>()
                    && (400..=599).contains(&code)
                {
                    return Some(code);
                }
            }
            offset = start.min(bytes.len());
        }
    }
    None
}

fn clip_single_line(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

fn sanitize_path(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let cleaned = raw.trim();
    if cleaned.is_empty() || cleaned.contains("://") || cleaned.contains(['=', '?', '#']) {
        return None;
    }
    Some(clip_single_line(cleaned, SUMMARY_CHARS))
}

fn sanitize_shown_path(raw: &str) -> Option<String> {
    let cleaned = sanitize_path(raw)?;
    let shown = cortana_files::shown_path(Path::new(&cleaned));
    Some(clip_single_line(&shown, SUMMARY_CHARS))
}

fn sanitize_identifier(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.'))
    {
        return None;
    }
    Some(trimmed)
}

fn is_local_timestamp(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 16
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
        && bytes[10] == b' '
        && bytes[11..13].iter().all(u8::is_ascii_digit)
        && bytes[13] == b':'
        && bytes[14..16].iter().all(u8::is_ascii_digit)
}

/// Attach only fixed lifecycle and registered tool names to the parent's active call.
pub(crate) struct ChildProgress<'a> {
    tracker: &'a TaskTracker,
    ctx: &'a ToolContext,
    id: String,
    finished: bool,
}
impl TaskTracker {
    pub(crate) fn child<'a>(&'a self, ctx: &'a ToolContext, id: &str) -> ChildProgress<'a> {
        let child = ChildProgress {
            tracker: self,
            ctx,
            id: id.into(),
            finished: false,
        };
        child.tool("subagent");
        child
    }
}
impl ChildProgress<'_> {
    pub(crate) fn tool(&self, name: &str) {
        let name = match name {
            "subagent" | "file_read" | "file_edit" | "file_write" | "mcp_search" | "mcp_call"
            | "macos_ui" => name,
            _ => "unknown",
        };
        ClaudeObserver::on_activity(
            self.tracker,
            self.ctx,
            ClaudeActivity::ToolStarted {
                tool_id: self.id.clone(),
                name: name.to_string(),
                summary: None,
            },
        );
        self.emit(name, false);
    }
    fn emit(&self, name: &str, error: bool) {
        if task_id(&self.ctx.run).is_none()
            && cortana_live::origin(&self.ctx.run) == crate::desktop::DESKTOP_TAPE
            && let Some(turn) = self.ctx.run.state.get(crate::hub::TURN_STATE_KEY)
            && let Some(desktop) = &self.tracker.0.lock().unwrap().desktop
        {
            let _=desktop.emit(json!({"event":"subagent_progress","turn":turn,"call_id":self.ctx.call.id,
                    "id":self.id,"name":name,"phase":if self.finished{"finished"}else if name=="subagent"{"started"}else{"tool"},"is_error":error}));
        }
    }
    pub(crate) fn finish(&mut self, error: bool) {
        self.finished = true;
        ClaudeObserver::on_activity(
            self.tracker,
            self.ctx,
            ClaudeActivity::ToolFinished {
                tool_id: self.id.clone(),
                is_error: error,
            },
        );
        self.emit("subagent", error);
    }
}
impl Drop for ChildProgress<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use cortana_claude_code::{
        Activity as ClaudeActivity, Observer as ClaudeObserver, WaitOutcome,
    };
    use cortana_core::{InMemoryTapeStore, RunContext, Tape, ToolCall, ToolContext};
    use cortana_live::{ORIGIN, TASK_ID, TaskObserver, TaskOutcome, TaskRunInfo};
    use serde_json::{Map, Value, json};

    use super::{MAX_LATEST_REPLIES, TaskTracker, sanitize_error_summary, summarize_task_tool};
    use crate::desktop::Desktop;

    fn sample_info(id: u64) -> TaskRunInfo {
        TaskRunInfo {
            id,
            origin: "desktop".into(),
            prompt: "check".into(),
            start: "now",
            every_minutes: None,
            created: 1_000,
            next: 1_000,
            resumed: false,
            cancellable: true,
        }
    }

    fn task_tool_context(task_id: u64, run_id: &str, call_id: &str) -> ToolContext {
        let store = Arc::new(InMemoryTapeStore::default());
        let run = RunContext {
            run_id: run_id.into(),
            tape: Tape::new(format!("cortana:task:{task_id}"), store),
            state: Arc::new(Map::from_iter([
                (ORIGIN.into(), json!("desktop")),
                (TASK_ID.into(), json!(task_id)),
            ])),
            step: 1,
        };
        ToolContext {
            run,
            call: ToolCall {
                id: call_id.into(),
                name: "claude_code".into(),
                arguments: json!({"prompt": "work"}),
            },
        }
    }

    #[test]
    fn concurrent_events_and_snapshots_maintain_strict_monotonic_seq_on_wire() {
        let tracker = TaskTracker::default();
        let (desktop, mut rx) = Desktop::channel();
        tracker.attach_desktop(desktop.clone());

        for id in 1..=4 {
            let _ = tracker.on_start(&sample_info(id));
        }

        let threads: Vec<_> = (1..=4_u64)
            .map(|id| {
                let tracker = tracker.clone();
                let desktop = desktop.clone();
                std::thread::spawn(move || {
                    for i in 0..40_usize {
                        tracker.set_pending_approvals(id, (i % 3) + 1);
                        if i % 10 == 0 {
                            tracker.emit_tasks_snapshot(
                                &desktop,
                                id * 100 + i as u64,
                                |seq, active| json!({"seq": seq, "count": active.len()}),
                            );
                        }
                        tracker.set_pending_approvals(id, 0);
                    }
                })
            })
            .collect();
        for handle in threads {
            handle.join().unwrap();
        }
        drop(desktop);

        let mut last_event_seq = 0_u64;
        let mut last_snapshot_seq = 0_u64;
        let mut snapshot_count = 0_usize;
        while let Ok(Some(frame)) = rx.try_recv() {
            if let Some(seq) = frame.get("seq").and_then(Value::as_u64) {
                assert_eq!(
                    seq,
                    last_event_seq + 1,
                    "event seq must be strictly consecutive on wire: {frame}"
                );
                assert!(
                    seq > last_snapshot_seq,
                    "event emitted after snapshot must have seq > snapshot.seq"
                );
                last_event_seq = seq;
            } else if let Some(result) = frame.get("result") {
                let snap_seq = result["seq"].as_u64().unwrap();
                assert_eq!(
                    snap_seq, last_event_seq,
                    "snapshot barrier must match exact latest preceding wire seq"
                );
                last_snapshot_seq = snap_seq;
                snapshot_count += 1;
            }
        }
        assert!(last_event_seq > 100);
        assert_eq!(snapshot_count, 16);
    }

    #[tokio::test]
    async fn codex_activity_updates_the_existing_task_tool() {
        use cortana_codex::Activity;
        let tracker = TaskTracker::default();
        let (desktop, mut rx) = Desktop::channel();
        tracker.attach_desktop(desktop);
        let mut sink = tracker.on_start(&sample_info(7)).unwrap();
        let mut ctx = task_tool_context(7, "run-7", "call-codex");
        ctx.call.name = "codex".into();
        cortana_core::Hook::on_run_start(&tracker, &ctx.run, "go")
            .await
            .unwrap();
        cortana_core::Hook::on_step_start(&tracker, &ctx.run)
            .await
            .unwrap();
        sink(cortana_core::RunEvent::ToolStart(ctx.call.clone()));
        while rx.try_recv().is_ok() {}
        let mut event = |activity| {
            cortana_codex::Observer::on_activity(&tracker, &ctx, activity);
            rx.try_recv().unwrap().unwrap()
        };
        assert_eq!(
            event(Activity::Session {
                session_id: "t".into()
            })["session_id"],
            "t"
        );
        assert_eq!(
            event(Activity::ContextTokens { tokens: 500 })["context_tokens"],
            500
        );
        let item = |done| Activity::Tool {
            id: "p".into(),
            name: "ApplyPatch".into(),
            summary: "2 files".into(),
            done,
            is_error: false,
        };
        assert_eq!(event(item(false))["activities"][0]["summary"], "2 files");
        assert_eq!(event(item(true))["activities"][0]["status"], "done");
        assert_eq!(
            summarize_task_tool("codex", &json!({"cwd":"/tmp/repo","title":"private"})).as_deref(),
            Some("/tmp/repo")
        );
        assert_eq!(
            summarize_task_tool("codex_sessions", &json!({"session":"s1"})).as_deref(),
            Some("session s1")
        );
    }

    #[tokio::test]
    async fn claude_activities_correlate_approval_outcomes_and_omit_unchanged_lists() {
        let tracker = TaskTracker::default();
        let (desktop, mut rx) = Desktop::channel();
        tracker.attach_desktop(desktop);

        let mut sink = tracker.on_start(&sample_info(7)).unwrap();
        let ctx = task_tool_context(7, "run-7", "call-cc");
        cortana_core::Hook::on_run_start(&tracker, &ctx.run, "go")
            .await
            .unwrap();
        cortana_core::Hook::on_step_start(&tracker, &ctx.run)
            .await
            .unwrap();
        sink(cortana_core::RunEvent::ToolStart(ctx.call.clone()));

        // Drain startup frames.
        while rx.try_recv().is_ok() {}

        // Session and ContextTokens must not carry the full activities array.
        tracker.on_activity(
            &ctx,
            ClaudeActivity::Session {
                session_id: "sess-1".into(),
            },
        );
        let f_sess = rx.try_recv().unwrap().unwrap();
        assert_eq!(f_sess["event"], "task_tool_activity");
        assert_eq!(f_sess["session_id"], "sess-1");
        assert!(f_sess.get("activities").is_none());

        tracker.on_activity(&ctx, ClaudeActivity::ContextTokens { tokens: 2048 });
        let f_tok = rx.try_recv().unwrap().unwrap();
        assert_eq!(f_tok["context_tokens"], 2048);
        assert!(f_tok.get("activities").is_none());

        // Duplicate ToolStarted upserts rather than creating a second entry.
        tracker.on_activity(
            &ctx,
            ClaudeActivity::ToolStarted {
                tool_id: "toolu_w".into(),
                name: "Write".into(),
                summary: Some("/tmp/out.txt".into()),
            },
        );
        tracker.on_activity(
            &ctx,
            ClaudeActivity::ToolStarted {
                tool_id: "toolu_w".into(),
                name: "Write".into(),
                summary: Some("/tmp/out.txt".into()),
            },
        );
        let _ = rx.try_recv().unwrap().unwrap();
        let f_dup = rx.try_recv().unwrap().unwrap();
        assert_eq!(f_dup["activities"].as_array().unwrap().len(), 1);

        // WaitingOwner with same tool_id transitions in place (no duplicate approval row).
        tracker.on_activity(
            &ctx,
            ClaudeActivity::WaitingOwner {
                tool_id: Some("toolu_w".into()),
                tool: "Write".into(),
                summary: Some("/tmp/out.txt".into()),
            },
        );
        let f_wait = rx.try_recv().unwrap().unwrap();
        assert_eq!(f_wait["waiting_approval"], true);
        let acts = f_wait["activities"].as_array().unwrap();
        assert_eq!(acts.len(), 1);
        assert_eq!(acts[0]["status"], "waiting_approval");

        // Denied outcome marks item denied, and subsequent ToolFinished(is_error: true) preserves denied.
        tracker.on_activity(
            &ctx,
            ClaudeActivity::Resumed {
                tool_id: Some("toolu_w".into()),
                outcome: WaitOutcome::Denied,
            },
        );
        let f_deny = rx.try_recv().unwrap().unwrap();
        assert_eq!(f_deny["waiting_approval"], false);
        assert_eq!(f_deny["activities"][0]["status"], "denied");

        tracker.on_activity(
            &ctx,
            ClaudeActivity::ToolFinished {
                tool_id: "toolu_w".into(),
                is_error: true,
            },
        );
        let f_fin = rx.try_recv().unwrap().unwrap();
        assert_eq!(f_fin["activities"][0]["status"], "denied");

        // Interrupted wait marks item interrupted, never done.
        tracker.on_activity(
            &ctx,
            ClaudeActivity::ToolStarted {
                tool_id: "toolu_b".into(),
                name: "Bash".into(),
                summary: Some("cargo test".into()),
            },
        );
        tracker.on_activity(
            &ctx,
            ClaudeActivity::WaitingOwner {
                tool_id: Some("toolu_b".into()),
                tool: "Bash".into(),
                summary: Some("cargo test".into()),
            },
        );
        tracker.on_activity(
            &ctx,
            ClaudeActivity::Resumed {
                tool_id: Some("toolu_b".into()),
                outcome: WaitOutcome::Interrupted,
            },
        );
        let _ = rx.try_recv().unwrap();
        let _ = rx.try_recv().unwrap();
        let f_int = rx.try_recv().unwrap().unwrap();
        assert_eq!(f_int["activities"][1]["status"], "interrupted");
    }

    #[test]
    fn summarize_task_tool_never_leaks_synthetic_secrets_or_private_content() {
        let cases = [
            (
                "shell",
                json!({"command": "curl -u synth_user:synth_pass_999 https://example.test/api"}),
                Some("curl"),
                &["synth_user", "synth_pass_999"][..],
            ),
            (
                "shell",
                json!({"command": "curl -H 'Authorization: Token synth_raw_tok_123' https://example.test"}),
                Some("curl"),
                &["synth_raw_tok_123", "Authorization"][..],
            ),
            (
                "shell",
                json!({"command": "curl -H 'Cookie: a=1; sid=synth_cookie_xyz' https://example.test"}),
                Some("curl"),
                &["synth_cookie_xyz", "Cookie"][..],
            ),
            (
                "shell",
                json!({"command": "PASSWORD=\"synth part1 part2\" cargo test --nocapture"}),
                Some("cargo test"),
                &["synth", "part1", "part2", "PASSWORD"][..],
            ),
            (
                "shell",
                json!({"command": "mysql -psynth_db_pass -h db.internal"}),
                Some("mysql"),
                &["synth_db_pass"][..],
            ),
            (
                "shell",
                json!({"command": "echo sk-synth1234567890"}),
                Some("echo"),
                &["sk-synth1234567890"][..],
            ),
            (
                "shell",
                json!({"command": "vault_cli synth_master_pw"}),
                Some("vault_cli"),
                &["synth_master_pw"][..],
            ),
            (
                "shell",
                json!({"command": "env -u SYNTH_SECRET_VAR curl https://example.test"}),
                Some("curl"),
                &["SYNTH_SECRET_VAR", "example.test"][..],
            ),
            (
                "shell",
                json!({"command": "git sk-synth1234567890"}),
                Some("git"),
                &["sk-synth1234567890"][..],
            ),
            (
                "shell",
                json!({"command": "npm run sk-synth1234567890"}),
                Some("npm run"),
                &["sk-synth1234567890"][..],
            ),
            (
                "file_write",
                json!({"path": "/tmp/work/out.txt", "content": "SECRET=synth_body_999"}),
                Some("/tmp/work/out.txt"),
                &["synth_body_999"][..],
            ),
            (
                "claude_code",
                json!({"cwd": "/tmp/repo", "prompt": "use api_key=synth_prompt_secret", "title": "secret synth_title"}),
                Some("/tmp/repo"),
                &["synth_prompt_secret", "synth_title"][..],
            ),
            (
                "claude_code",
                json!({"session": "free text synth_session_secret"}),
                None,
                &["synth_session_secret"][..],
            ),
            (
                "memory",
                json!({"command": "sk-synth_arbitrary_cmd", "path": "notes.md"}),
                None,
                &["sk-synth_arbitrary_cmd"][..],
            ),
            (
                "memory",
                json!({"command": "view", "path": "MEMORY.md"}),
                Some("view MEMORY.md"),
                &[][..],
            ),
            (
                "mcp_call",
                json!({"server": "linear", "tool": "search", "arguments": {"token": "synth_mcp_tok"}}),
                Some("linear/search"),
                &["synth_mcp_tok"][..],
            ),
            (
                "mcp_call",
                json!({"server": "linear synth_free_text", "tool": "search"}),
                None,
                &["synth_free_text"][..],
            ),
            (
                "mcp_read",
                json!({"server": "docs", "uri": "https://u:synth_url_pass@docs.example.test/p?key=synth_q"}),
                Some("docs · https://docs.example.test"),
                &["synth_url_pass", "synth_q"][..],
            ),
            (
                "mcp_read",
                json!({"server": "vault", "uri": "secret://synth_prod_db_password/latest"}),
                Some("vault"),
                &["synth_prod_db_password", "secret://"][..],
            ),
            (
                "mcp_read",
                json!({"server": "op", "uri": "op://synth_private_vault/synth_bank_item/password"}),
                Some("op"),
                &["synth_private_vault", "synth_bank_item"][..],
            ),
            (
                "mcp_read",
                json!({"server": "docs", "uri": "https://user:synth-pass/x"}),
                Some("docs"),
                &["user", "synth-pass"][..],
            ),
            (
                "mcp_read",
                json!({"server": "docs", "uri": "https://user:1234/x"}),
                Some("docs"),
                &["user", "1234"][..],
            ),
            (
                "shell",
                json!({"command": "env --argv0 synth_fake_argv0 curl https://example.test"}),
                Some("curl"),
                &["synth_fake_argv0", "example.test"][..],
            ),
            (
                "shell",
                json!({"command": "env -a synth_fake_argv0 curl https://example.test"}),
                Some("curl"),
                &["synth_fake_argv0", "example.test"][..],
            ),
            (
                "shell",
                json!({"command": "env --unknown-flag synth_secret_arg curl https://example.test"}),
                None,
                &["synth_secret_arg", "example.test"][..],
            ),
            (
                "shell",
                json!({"command": "env -S 'echo -n' synth_secret_token"}),
                None,
                &["synth_secret_token"][..],
            ),
            (
                "shell",
                json!({"command": "env --split-string='curl -s' synth_secret_token"}),
                None,
                &["synth_secret_token"][..],
            ),
            (
                "shell",
                json!({"command": "env --split-string 'curl -s' synth_secret_token"}),
                None,
                &["synth_secret_token"][..],
            ),
            (
                "shell",
                json!({"command": "env -Secho synth_secret_token"}),
                None,
                &["synth_secret_token"][..],
            ),
            (
                "task_create",
                json!({"start": "synth_free_text_start", "prompt": "synth_prompt"}),
                Some("后台任务"),
                &["synth_free_text_start", "synth_prompt"][..],
            ),
            (
                "task_create",
                json!({"every_minutes": 15, "prompt": "synth_prompt"}),
                Some("每 15 分钟"),
                &["synth_prompt"][..],
            ),
            (
                "transcript_read",
                json!({"tape": "desktop~t7", "from": 1}),
                None,
                &["desktop~t7"][..],
            ),
        ];

        for (tool, args, expected, forbidden) in cases {
            let summary = summarize_task_tool(tool, &args);
            assert_eq!(summary.as_deref(), expected, "tool={tool}");
            if let Some(text) = &summary {
                for secret in forbidden {
                    assert!(
                        !text.contains(secret),
                        "tool {tool} leaked `{secret}` in `{text}`"
                    );
                }
            }
        }

        let error_cases = [
            (
                "model call failed (OpenAI HTTP 401 Unauthorized: {\"error\":{\"api_key\":\"sk-synth1234567890\"}})",
                "接口认证或权限失败（HTTP 401）",
                &["sk-synth1234567890", "api_key"][..],
            ),
            (
                "OpenAI HTTP 429 Too Many Requests: password: synth_raw_pw TOKEN=\"multi word secret\"",
                "接口请求过于频繁（HTTP 429）",
                &["synth_raw_pw", "multi word secret", "TOKEN"][..],
            ),
            (
                "HTTP 502 from https://u:synth_err_pass@api.example.test/v1?token=synth_q Authorization: Token synth_tok",
                "上游服务错误（HTTP 502）",
                &["synth_err_pass", "synth_q", "synth_tok", "api.example.test"][..],
            ),
            (
                "request failed: password: synth_pw_123 SECRET=\"a b c\" https://user:synth_url_pw@internal.test/x",
                "任务执行失败",
                &["synth_pw_123", "a b c", "synth_url_pw", "internal.test"][..],
            ),
            (
                "maximum steps exceeded (limit 12)",
                "达到最大步数限制（12 步）",
                &[][..],
            ),
            (
                "model call failed (upstream timeout while sending UNFORESEEN_SYNTH_TOKEN_XYZ)",
                "请求超时",
                &["UNFORESEEN_SYNTH_TOKEN_XYZ"][..],
            ),
            (
                "tape store failed (SQLITE_BUSY on /private/synth_path)",
                "记录存储读写失败",
                &["synth_path"][..],
            ),
        ];
        for (raw, expected, forbidden) in error_cases {
            let err = sanitize_error_summary(raw).unwrap();
            assert_eq!(err, expected, "raw={raw}");
            for secret in forbidden {
                assert!(!err.contains(secret), "error leaked `{secret}` in `{err}`");
            }
        }
        assert_eq!(sanitize_error_summary("   \n  "), None);
    }

    #[tokio::test]
    async fn tool_end_propagates_closed_sub_activities_and_clears_waiting_approval() {
        let tracker = TaskTracker::default();
        let (desktop, mut rx) = Desktop::channel();
        tracker.attach_desktop(desktop);

        let mut sink = tracker.on_start(&sample_info(12)).unwrap();
        let ctx = task_tool_context(12, "run-12", "call-cc");
        cortana_core::Hook::on_run_start(&tracker, &ctx.run, "go")
            .await
            .unwrap();
        cortana_core::Hook::on_step_start(&tracker, &ctx.run)
            .await
            .unwrap();
        sink(cortana_core::RunEvent::ToolStart(ctx.call.clone()));
        tracker.on_activity(
            &ctx,
            ClaudeActivity::ToolStarted {
                tool_id: "toolu_run".into(),
                name: "Bash".into(),
                summary: Some("cargo test".into()),
            },
        );
        tracker.on_activity(
            &ctx,
            ClaudeActivity::WaitingOwner {
                tool_id: Some("toolu_wait".into()),
                tool: "Write".into(),
                summary: Some("/tmp/out.txt".into()),
            },
        );
        while rx.try_recv().is_ok() {}

        sink(cortana_core::RunEvent::ToolEnd(cortana_core::ToolResult {
            call_id: "call-cc".into(),
            name: "claude_code".into(),
            content: "Claude Code exited without a result (exit status: 1)".into(),
            images: Vec::new(),
            is_error: true,
        }));

        let finished = rx.try_recv().unwrap().unwrap();
        assert_eq!(finished["event"], "task_tool_finished");
        assert_eq!(finished["is_error"], true);
        let activities = finished["activities"]
            .as_array()
            .expect("closed sub-activities pushed on task_tool_finished");
        assert_eq!(activities.len(), 2);
        assert_eq!(activities[0]["id"], "toolu_run");
        assert_eq!(activities[0]["status"], "error");
        assert_eq!(activities[0]["is_error"], true);
        assert!(activities[0]["finished_at"].as_u64().is_some());
        assert_eq!(activities[1]["id"], "toolu_wait");
        assert_eq!(activities[1]["status"], "interrupted");
        assert!(activities[1]["finished_at"].as_u64().is_some());

        let approval = rx.try_recv().unwrap().unwrap();
        assert_eq!(approval["event"], "task_approval");
        assert_eq!(approval["waiting_approval"], false);
    }

    #[test]
    fn try_emit_tasks_snapshot_rejects_stale_end_version_until_reread() {
        let tracker = TaskTracker::default();
        let (desktop, mut rx) = Desktop::channel();
        tracker.attach_desktop(desktop.clone());

        let _ = tracker.on_start(&sample_info(21));
        let before = tracker.end_version();
        tracker.on_end(21, TaskOutcome::Completed);
        while rx.try_recv().is_ok() {}

        assert!(
            !tracker.try_emit_tasks_snapshot(&desktop, 9, before, false, |seq, _| {
                json!({"seq": seq, "tasks": []})
            })
        );
        assert!(
            rx.try_recv().is_err(),
            "stale snapshot must not emit response"
        );

        let refreshed = tracker.end_version();
        assert!(
            tracker.try_emit_tasks_snapshot(&desktop, 9, refreshed, false, |seq, _| {
                json!({"seq": seq, "tasks": []})
            })
        );
        let response = rx.try_recv().unwrap().unwrap();
        assert_eq!(response["id"], 9);
        assert_eq!(response["result"]["tasks"], json!([]));
    }

    #[test]
    fn on_reply_emits_delivering_phase_and_bounds_latest_reply_cache() {
        let tracker = TaskTracker::default();
        let (desktop, mut rx) = Desktop::channel();
        tracker.attach_desktop(desktop);

        let _ = tracker.on_start(&sample_info(10));
        let _ = rx.try_recv().unwrap(); // task_started

        tracker.on_reply(10, 42);
        assert_eq!(tracker.latest_reply(10), Some(42));
        let phase = rx.try_recv().unwrap().unwrap();
        assert_eq!(phase["event"], "task_phase");
        assert_eq!(phase["task"], 10);
        assert_eq!(phase["phase"], "delivering");
        assert!(phase["at"].as_u64().is_some(), "task_phase must include at");

        tracker.on_end(10, TaskOutcome::Completed);
        assert_eq!(tracker.latest_reply(10), None);

        for id in 1..=(MAX_LATEST_REPLIES as u64 + 10) {
            tracker.on_reply(id, id * 10);
        }
        assert_eq!(tracker.latest_reply(1), None);
        assert_eq!(
            tracker.latest_reply(MAX_LATEST_REPLIES as u64 + 10),
            Some((MAX_LATEST_REPLIES as u64 + 10) * 10)
        );
    }
}
