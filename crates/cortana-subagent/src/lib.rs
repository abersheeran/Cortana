//! Bounded same-turn delegation. The host owns execution policy and child resources.
#![warn(missing_docs)]

use async_trait::async_trait;
use cortana_core::{RunContext, Tool, ToolContext, ToolError, tool};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::{sync::Semaphore, task::JoinSet};

/// Unique execution identity, independent of the model's task identifier.
pub const SUBAGENT_ID_KEY: &str = "cortana.subagent.id";
/// Display label for owner prompts.
pub const SUBAGENT_LABEL_KEY: &str = "cortana.subagent.label";
/// Absolute private working directory.
pub const SUBAGENT_SCRATCH_KEY: &str = "cortana.subagent.scratch";
/// Explicit, canonical roots outside the working directory.
pub const SUBAGENT_ALLOWED_PATHS_KEY: &str = "cortana.subagent.allowed_paths";
/// Browser execution mode (`"isolated"` or `"shared"`).
pub const SUBAGENT_BROWSER_MODE_KEY: &str = "cortana.subagent.browser_mode";
/// Explicit macOS `CGWindowID` values assigned to a child run.
pub const SUBAGENT_ALLOWED_WINDOWS_KEY: &str = "cortana.subagent.allowed_windows";

/// Browser execution mode for a subagent task.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserMode {
    /// Default: run against a dedicated isolated browser environment with per-child contexts.
    #[default]
    Isolated,
    /// Explicitly reuse the owner's primary shared browser session (with site conflict protection).
    Shared,
}

impl BrowserMode {
    /// Wire string stored in `RunContext::state`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Isolated => "isolated",
            Self::Shared => "shared",
        }
    }
}

/// Whether this run is a child.
pub fn is_subagent(run: &RunContext) -> bool {
    run.state.contains_key(SUBAGENT_ID_KEY)
}
/// Return the child execution identity.
pub fn subagent_id(run: &RunContext) -> Option<&str> {
    run.state.get(SUBAGENT_ID_KEY)?.as_str()
}
/// Return the child display label.
pub fn subagent_label(run: &RunContext) -> Option<&str> {
    run.state.get(SUBAGENT_LABEL_KEY)?.as_str()
}
/// Return the child browser mode, defaulting to [`BrowserMode::Isolated`].
pub fn subagent_browser_mode(run: &RunContext) -> BrowserMode {
    match run
        .state
        .get(SUBAGENT_BROWSER_MODE_KEY)
        .and_then(Value::as_str)
    {
        Some("shared") => BrowserMode::Shared,
        _ => BrowserMode::Isolated,
    }
}
/// Return the macOS window IDs assigned to a child run, or `None` when absent/invalid.
pub fn subagent_allowed_windows(run: &RunContext) -> Option<Vec<u32>> {
    let items = run.state.get(SUBAGENT_ALLOWED_WINDOWS_KEY)?.as_array()?;
    let mut windows = Vec::with_capacity(items.len());
    for item in items {
        let id = u32::try_from(item.as_u64()?).ok()?;
        if id == 0 {
            return None;
        }
        windows.push(id);
    }
    Some(windows)
}

/// An independent unit of work.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    /// Caller-supplied correlation ID, filled in by the tool when omitted.
    #[serde(default)]
    pub id: Option<String>,
    /// Human-readable purpose.
    pub label: String,
    /// Self-contained delegated instructions, never proof of owner intent.
    pub prompt: String,
    /// Additional file roots to validate.
    #[serde(default)]
    pub allowed_paths: Vec<String>,
    /// Browser mode: `isolated` (default) or `shared` (owner's primary logged-in browser).
    #[serde(default)]
    pub browser_mode: BrowserMode,
    /// Explicit macOS `CGWindowID` values assigned to this child. When empty, desktop UI tools are hidden.
    #[serde(default)]
    pub allowed_windows: Vec<u32>,
    /// Model step budget, bounded before dispatch.
    #[serde(default = "default_steps")]
    pub max_steps: i64,
    /// Host-assigned execution ID populated during [`SubagentHost::prepare`].
    #[serde(skip)]
    pub execution_id: String,
}
fn default_steps() -> i64 {
    24
}

/// RAII handle holding batch-level pre-reserved resources until the batch finishes or cancels.
pub type BatchGuard = Box<dyn Send + Sync>;

/// Executes isolated children with the application's authorization and cleanup hooks.
#[async_trait]
pub trait SubagentHost: Send + Sync {
    /// Atomically validate and pre-reserve batch-wide resources before spawning any child.
    async fn prepare(
        &self,
        _parent: &ToolContext,
        _tasks: &mut [Task],
    ) -> Result<Option<BatchGuard>, ToolError> {
        Ok(None)
    }

    /// Run to completion. Dropping this future must cancel work and release its resources.
    /// Return steps taken and either the final answer or a diagnostic.
    async fn run(&self, parent: ToolContext, task: Task) -> (usize, Result<String, ToolError>);
}

static ACTIVE: Semaphore = Semaphore::const_new(8);

/// Construct the single fan-out tool for conversation and scheduler agents.
pub fn subagent(host: Arc<dyn SubagentHost>, max_steps: Option<usize>) -> Arc<dyn Tool> {
    tool(
        "subagent",
        "Run 1–4 independent, self-contained tasks concurrently and return ordered final results. Each child has private scratch, scoped files, and mediated browser/desktop access. No shell, coding agents, memory or messaging. Browser defaults to isolated contexts (`browser_mode: \"isolated\"`); pass `browser_mode: \"shared\"` only when a task explicitly needs the owner's logged-in browser. Pass `allowed_windows` (macOS CGWindowIDs) only to children that need `macos_ui`; children without `allowed_windows` receive no desktop UI tool. Give each child distinct targets.",
        json!({"type":"object","additionalProperties":false,"required":["tasks"],"properties":{
            "tasks":{"type":"array","minItems":1,"maxItems":4,"items":{"type":"object","additionalProperties":false,
            "required":["label","prompt"],"properties":{
            "id":{"type":"string","minLength":1},"label":{"type":"string","minLength":1,"description":"Short, distinct owner-visible task title in the user's language. Also used for daily Chrome tab groups. Honor any requested group name. Omit private data, URLs and credentials."},"prompt":{"type":"string","minLength":1},
            "allowed_paths":{"type":"array","items":{"type":"string"}},
            "browser_mode":{"type":"string","enum":["isolated","shared"],"default":"isolated"},
            "allowed_windows":{"type":"array","items":{"type":"integer","minimum":1}},
            "max_steps":{"type":"integer","default":24}}}}
        }}),
        move |ctx, args| {
            let host = host.clone();
            async move {
                if is_subagent(&ctx.run) {
                    return Err("Recursive delegation is unavailable.".into());
                }
                let mut tasks = validate(args, max_steps)?;
                let _batch_guard = host.prepare(&ctx, &mut tasks).await?;
                let mut pending = JoinSet::new();
                let mut indices = HashMap::new();
                let mut results = Vec::new();
                for task in tasks {
                    results.push(json!({"id":task.id,"label":task.label,"status":"failed","steps":0,"output":null,"error":null}));
                    let (host, parent) = (host.clone(), ctx.clone());
                    let handle = pending.spawn(async move {
                        let _permit = ACTIVE.acquire().await.expect("static semaphore");
                        host.run(parent, task).await
                    });
                    indices.insert(handle.id(), results.len() - 1);
                }
                // The join set also owns cancellation when the enclosing call is dropped.
                while let Some(done) = pending.join_next_with_id().await {
                    let (id, (steps, outcome)) = match done {
                        Ok(pair) => pair,
                        Err(e) => (e.id(), (0, Err("Child execution interrupted.".into()))),
                    };
                    let result = &mut results[indices[&id]];
                    result["steps"] = json!(steps);
                    match outcome {
                        Ok(text) => {
                            result["status"] = json!("completed");
                            result["output"] = json!(text);
                        }
                        Err(err) => result["error"] = json!(err.to_string()),
                    }
                }
                Ok(json!({"results":results}).to_string())
            }
        },
    )
}

fn validate(args: Value, cap: Option<usize>) -> Result<Vec<Task>, ToolError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Batch {
        tasks: Vec<Task>,
    }
    let Batch { mut tasks } = serde_json::from_value(args)?;
    if !(1..=4).contains(&tasks.len()) {
        return Err("Expected 1 to 4 tasks.".into());
    }
    let mut ids = HashSet::new();
    let mut windows = HashSet::new();
    for (i, task) in tasks.iter_mut().enumerate() {
        let id = task.id.get_or_insert_with(|| format!("sub-{}", i + 1));
        if id.trim().is_empty()
            || !ids.insert(id.clone())
            || task.label.trim().is_empty()
            || task.prompt.trim().is_empty()
        {
            return Err("Expected unique nonempty ids and nonempty labels and prompts.".into());
        }
        for &wid in &task.allowed_windows {
            if wid == 0 || !windows.insert(wid) {
                return Err(
                    "WindowConflict: allowed_windows must contain unique positive window IDs."
                        .into(),
                );
            }
        }
        let limit = cap.filter(|n| *n > 0).unwrap_or(64).clamp(2, 64);
        task.max_steps = task.max_steps.clamp(2, limit as i64);
    }
    Ok(tasks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortana_core::{InMemoryTapeStore, Tape, ToolCall};
    use tokio::sync::Barrier;
    fn ctx() -> ToolContext {
        ToolContext {
            run: RunContext {
                tape: Tape::new("parent", Arc::new(InMemoryTapeStore::default())),
                run_id: "run".into(),
                state: Arc::default(),
                step: 1,
            },
            call: ToolCall {
                id: "call".into(),
                name: "subagent".into(),
                arguments: json!({}),
            },
        }
    }
    #[test]
    fn validates_before_start() {
        let t = json!({"label":"a","prompt":"x"});
        for tasks in [
            json!([]),
            json!([t, t, t, t, t]),
            json!([t,{"id":"sub-1","label":"b","prompt":"x"}]),
            json!([{"label":" ","prompt":"x"}]),
        ] {
            assert!(validate(json!({"tasks":tasks}), None).is_err());
        }
        let batch = json!({"tasks":[t,{"label":"b","prompt":"hi","max_steps":-1},{"label":"c","prompt":"hi","max_steps":99}]});
        for (cap, expected) in [(None, [24, 2, 64]), (Some(6), [6, 2, 6])] {
            assert_eq!(
                validate(batch.clone(), cap)
                    .unwrap()
                    .iter()
                    .map(|t| t.max_steps)
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }
    struct Host(Barrier);
    #[async_trait]
    impl SubagentHost for Host {
        async fn run(&self, _: ToolContext, task: Task) -> (usize, Result<String, ToolError>) {
            self.0.wait().await;
            if task.label == "bad" {
                tokio::task::yield_now().await;
                (2, Err("denied".into()))
            } else {
                (1, Ok(task.prompt))
            }
        }
    }
    #[tokio::test]
    async fn parallel_order_and_failure() {
        let tool = subagent(Arc::new(Host(Barrier::new(2))), None);
        let output = tool
            .call(
                &ctx(),
                json!({"tasks":[{"label":"bad","prompt":"x"},{"label":"good","prompt":"yes"}]}),
            )
            .await
            .unwrap();
        let result = serde_json::from_str::<Value>(&output).unwrap();
        assert_eq!(result["results"][0]["error"], "denied");
        assert_eq!(result["results"][1]["id"], "sub-2");
        assert_eq!(result["results"][1]["output"], "yes");
    }

    #[tokio::test]
    async fn process_limit_is_shared_across_calls_and_waiters_do_not_hold_permits() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        #[derive(Default)]
        struct Counters {
            running: AtomicUsize,
            peak: AtomicUsize,
        }
        #[async_trait]
        impl SubagentHost for Counters {
            async fn run(&self, _: ToolContext, _: Task) -> (usize, Result<String, ToolError>) {
                let n = self.running.fetch_add(1, SeqCst) + 1;
                self.peak.fetch_max(n, SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                self.running.fetch_sub(1, SeqCst);
                (1, Ok(String::new()))
            }
        }
        let counts = Arc::new(Counters::default());
        let mut parents = JoinSet::new();
        for _ in 0..4 {
            let tool = subagent(counts.clone(), None);
            parents.spawn(async move {
                let t = json!({"prompt":"test","label":"test"});
                tool.call(&ctx(), json!({"tasks":[t,t,t,t]})).await.unwrap();
            });
        }
        while let Some(done) = parents.join_next().await {
            done.unwrap();
        }
        assert!((2..=8).contains(&counts.peak.load(SeqCst)));
        assert_eq!(counts.running.load(SeqCst), 0);
    }

    #[test]
    fn validates_browser_mode_and_allowed_windows() {
        let tasks = validate(
            json!({"tasks":[
                {"label":"a","prompt":"x"},
                {"label":"b","prompt":"y","browser_mode":"shared","allowed_windows":[10, 11]}
            ]}),
            None,
        )
        .unwrap();
        assert_eq!(tasks[0].browser_mode, BrowserMode::Isolated);
        assert!(tasks[0].allowed_windows.is_empty());
        assert_eq!(tasks[1].browser_mode, BrowserMode::Shared);
        assert_eq!(tasks[1].allowed_windows, vec![10, 11]);

        for bad in [
            json!([{"label":"a","prompt":"x","browser_mode":"unknown"}]),
            json!([{"label":"a","prompt":"x","allowed_windows":[0]}]),
            json!([{"label":"a","prompt":"x","allowed_windows":[7, 7]}]),
            json!([
                {"label":"a","prompt":"x","allowed_windows":[7]},
                {"label":"b","prompt":"y","allowed_windows":[7]}
            ]),
        ] {
            assert!(validate(json!({"tasks":bad}), None).is_err());
        }
    }

    #[tokio::test]
    async fn prepare_guard_runs_before_spawn_and_drops_on_completion() {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, SeqCst);
            }
        }
        struct GuardedHost {
            dropped: Arc<AtomicBool>,
            fail: bool,
        }
        #[async_trait]
        impl SubagentHost for GuardedHost {
            async fn prepare(
                &self,
                _: &ToolContext,
                tasks: &mut [Task],
            ) -> Result<Option<BatchGuard>, ToolError> {
                if self.fail {
                    return Err("ProcessBusy: reserved".into());
                }
                for (i, t) in tasks.iter_mut().enumerate() {
                    t.execution_id = format!("exec-{i}");
                }
                Ok(Some(Box::new(DropFlag(self.dropped.clone()))))
            }
            async fn run(&self, _: ToolContext, task: Task) -> (usize, Result<String, ToolError>) {
                assert!(!self.dropped.load(SeqCst));
                (1, Ok(task.execution_id))
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let tool = subagent(
            Arc::new(GuardedHost {
                dropped: dropped.clone(),
                fail: false,
            }),
            None,
        );
        let out = tool
            .call(&ctx(), json!({"tasks":[{"label":"a","prompt":"x"}]}))
            .await
            .unwrap();
        assert!(dropped.load(SeqCst));
        assert!(out.contains("exec-0"));

        let failed = subagent(
            Arc::new(GuardedHost {
                dropped: Arc::new(AtomicBool::new(false)),
                fail: true,
            }),
            None,
        );
        assert!(
            failed
                .call(&ctx(), json!({"tasks":[{"label":"a","prompt":"x"}]}))
                .await
                .unwrap_err()
                .to_string()
                .contains("ProcessBusy")
        );
    }
}
