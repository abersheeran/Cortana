//! Local time, queued tasks, and idle sleep for a Cortana process.
#![warn(missing_docs)]

mod activity;
mod clock;
mod tasks;

use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::Duration,
};

use async_trait::async_trait;
use cortana_core::{Agent, BoxError, Hook, RunEvent, Tool};

use activity::Activity;
use clock::Clock;
use tasks::Tasks;

const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

pub use activity::Turn;
pub use clock::UtcOffset;
pub use tasks::{
    ORIGIN, RunningTaskSummary, TASK_ID, THREAD, TaskOutcome, TaskRetryInfo, TaskRetryPolicy,
    TaskRunInfo, TaskSnapshot, is_task, origin, task_id, task_tape, thread,
};

/// Observes live task occurrence lifecycles and streaming kernel events.
pub trait TaskObserver: Send + Sync {
    /// Called when a task occurrence starts its model run.
    ///
    /// May return an event callback passed to `RunOptions::on_event` for the duration of the run.
    fn on_start(&self, info: &TaskRunInfo) -> Option<Box<dyn FnMut(RunEvent) + Send>> {
        let _ = info;
        None
    }

    /// Called after an occurrence records its reply event on `cortana:task:{id}`.
    fn on_reply(&self, id: u64, reply_id: u64) {
        let _ = (id, reply_id);
    }

    /// Called after a started occurrence exits and is removed from the active task set.
    fn on_end(&self, id: u64, outcome: TaskOutcome) {
        let _ = (id, outcome);
    }
}

/// Settings supplied by the application.
pub struct LiveConfig {
    /// Path to the JSON task file.
    pub tasks_path: PathBuf,
    /// Owner's fixed UTC offset.
    pub offset: UtcOffset,
    /// How long to remain idle before sleeping. Zero disables automatic sleep.
    pub idle: Duration,
    /// Backoff for an occurrence stopped by a transient model failure.
    pub retry: TaskRetryPolicy,
}

/// The application's destination for task replies.
#[async_trait]
pub trait Outbox: Send + Sync {
    /// Whether this process can deliver to the given conversation.
    fn accepts(&self, origin: &str) -> bool;

    /// Resolve the physical delivery channel for a task occurrence.
    ///
    /// Defaults to `origin`. Hosts with cross-channel topic continuation can follow
    /// owner follow-ups on `thread` so results return to the channel the owner used
    /// for that specific work.
    async fn resolve_destination(&self, origin: &str, thread: &str, created_at: i64) -> String {
        let _ = (thread, created_at);
        origin.to_owned()
    }

    /// Deliver a recorded task reply to the owner in its conversation and topic.
    async fn send(&self, origin: &str, thread: &str, text: &str) -> Result<(), BoxError>;
}

/// Work supplied by the application for idle and manual sleep.
#[async_trait]
pub trait Sleeper: Send + Sync {
    /// Perform one sleep pass and return a summary for the owner.
    async fn sleep(&self) -> Result<String, BoxError>;
}

/// A cheap-to-clone handle to a process's task queue and activity state.
#[derive(Clone)]
pub struct Live(Arc<Inner>);

struct Inner {
    clock: Clock,
    tasks: Tasks,
    activity: Arc<Activity>,
    idle: Duration,
    retry: TaskRetryPolicy,
    sleeper: Arc<dyn Sleeper>,
    task_cancelled: OnceLock<Box<dyn Fn(u64) + Send + Sync>>,
    task_observer: OnceLock<Arc<dyn TaskObserver>>,
}

impl Live {
    /// Open the task queue and bind the sleep job. A missing file starts an empty queue.
    pub fn open(config: LiveConfig, sleeper: Arc<dyn Sleeper>) -> Result<Self, BoxError> {
        Ok(Self(Arc::new(Inner {
            clock: Clock(config.offset),
            tasks: Tasks::open(config.tasks_path)?,
            activity: Arc::new(Activity::new()),
            idle: config.idle,
            retry: config.retry,
            sleeper,
            task_cancelled: OnceLock::new(),
            task_observer: OnceLock::new(),
        })))
    }

    /// Supply the task creation, listing, and cancellation tools to the agent.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        tasks::tools(self)
    }

    /// Return the current date and time in the owner's configured time zone.
    pub fn current_time(&self) -> String {
        self.0.clock.current_time()
    }

    /// Supply a hook that adds the owner's current local time before each model call.
    pub fn hook(&self) -> Arc<dyn Hook> {
        Arc::new(self.0.clock)
    }

    /// Wait for exclusive access to a conversation tape and for any ongoing sleep to finish.
    ///
    /// Requesting a turn interrupts automatic sleep, and releasing it restarts
    /// the idle timer. Task runs keep Cortana awake without restarting it.
    /// Release a turn before taking another or requesting manual sleep.
    pub async fn turn(&self, tape: &str) -> Turn {
        self.0.activity.turn(tape, true).await
    }

    /// Wait for active turns, then run a sleep pass while new turns wait.
    pub async fn sleep(&self) -> Result<String, BoxError> {
        self.0.activity.sleep(&*self.0.sleeper).await
    }

    /// Start an idle sleep timer if none is armed, without interrupting sleep.
    pub fn arm_sleep_if_idle(&self) {
        self.0.activity.arm_sleep_if_idle();
    }

    /// Whether this process is sleeping and how many task occurrences it is running.
    pub fn activity(&self) -> (bool, usize) {
        (self.0.activity.sleeping(), self.0.tasks.running_count())
    }

    /// Whether the task has an active occurrence in this process.
    pub fn is_task_running(&self, id: u64) -> bool {
        self.0.tasks.is_running(id)
    }

    /// Register the host callback for explicit cancellation of a task.
    /// Register once before starting the scheduler. Cancelling from within the
    /// same task only removes future occurrences and leaves the running one alone.
    pub fn on_task_cancel(&self, callback: impl Fn(u64) + Send + Sync + 'static) {
        let _ = self.0.task_cancelled.set(Box::new(callback));
    }

    /// Register the host observer for task execution progress and lifecycle events.
    /// Register once before starting the scheduler.
    pub fn on_task_observer(&self, observer: Arc<dyn TaskObserver>) {
        let _ = self.0.task_observer.set(observer);
    }

    /// Recheck the outbox after a change in delivery routes. Wait for any workers
    /// that lost their route to stop, keeping their saved tasks available for recovery.
    /// Newly accepted origins recover missed, interrupted and undelivered work.
    pub async fn reconcile(&self) {
        self.0.tasks.reconcile().await;
    }

    /// Run the process's task scheduler and idle sleep loop until dropped.
    ///
    /// Run one scheduler per handle and its clones. Dropping it cancels its
    /// workers. On startup, it resumes interrupted and retrying occurrences and
    /// delivers replies still waiting to be sent.
    pub async fn run(self, agent: Arc<Agent>, outbox: Arc<dyn Outbox>) {
        self.run_until(agent, outbox, std::future::pending()).await;
    }

    /// Run the scheduler until `shutdown` resolves, then give workers time to save their progress.
    pub async fn run_until(
        self,
        agent: Arc<Agent>,
        outbox: Arc<dyn Outbox>,
        shutdown: impl Future<Output = ()>,
    ) {
        let mut workers = tokio::task::JoinSet::new();
        let (registration, updates) = self.0.tasks.register();
        tokio::select! {
            biased;
            () = shutdown => (),
            () = async {
                tokio::join!(
                    self.run_tasks(agent, outbox, &mut workers, updates),
                    self.0.activity.sleep_when_idle(self.0.idle, &*self.0.sleeper),
                );
            } => (),
        }
        self.0.tasks.request_shutdown();
        if tokio::time::timeout(SHUTDOWN_GRACE, async {
            while workers.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            workers.shutdown().await;
        }
        drop(registration);
    }
}

#[cfg(test)]
mod tests;
