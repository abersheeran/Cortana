use std::{
    collections::{BTreeMap, HashMap, HashSet, hash_map::Entry},
    fs::{self, File, OpenOptions},
    io::{self, BufReader},
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use cortana_core::{
    Agent, AssistantMessage, BoxError, EntryKind, Message, RunContext, RunOptions, Tape, TapeEntry,
    Tool, tool,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot, watch},
    task::{self, JoinSet},
    time,
};

use crate::{
    Live, Outbox, UtcOffset,
    clock::{MINUTE_MS, now},
};

const RECHECK: Duration = Duration::from_secs(60);
/// Run state key for the delivery conversation.
pub const ORIGIN: &str = "cortana.live.origin";
/// Run state key containing a scheduled task's ID.
pub const TASK_ID: &str = "cortana.live.task";
/// Run state key for the conversation's destination tape.
pub const THREAD: &str = "cortana.live.thread";
const TIME_RANGE: &str = "Task schedule is out of range";
const TASK_ANCHOR: &str = "task";
const TASK_REPLY: &str = "task_reply";
const TASK_DELIVERED: &str = "task_delivered";
const TASK_DELIVERY_FAILED: &str = "task_delivery_failed";

/// The conversation this run serves, defaulting to the run's tape name.
pub fn origin(run: &RunContext) -> &str {
    run.state
        .get(ORIGIN)
        .and_then(Value::as_str)
        .unwrap_or_else(|| run.tape.name())
}

/// Whether this is a scheduled task run.
pub fn is_task(run: &RunContext) -> bool {
    run.state.contains_key(TASK_ID)
}

/// The scheduled task ID, when present.
pub fn task_id(run: &RunContext) -> Option<u64> {
    run.state.get(TASK_ID).and_then(Value::as_u64)
}

/// The topic tape this run serves, defaulting to the run's tape name.
pub fn thread(run: &RunContext) -> &str {
    run.state
        .get(THREAD)
        .and_then(Value::as_str)
        .unwrap_or_else(|| run.tape.name())
}

#[cfg(test)]
#[test]
fn origin_uses_the_task_conversation_or_falls_back_to_the_tape() {
    let mut run = RunContext {
        run_id: "test".into(),
        tape: cortana_core::Tape::new("cli", Arc::new(cortana_core::InMemoryTapeStore::default())),
        state: Arc::default(),
        step: 0,
    };
    assert_eq!(origin(&run), "cli");
    assert_eq!(thread(&run), "cli");
    assert!(!is_task(&run));
    assert_eq!(task_id(&run), None);
    run.tape = cortana_core::Tape::new(
        "cortana:task:12",
        Arc::new(cortana_core::InMemoryTapeStore::default()),
    );
    run.state = Arc::new(Map::from_iter([
        (ORIGIN.into(), json!("telegram:-42")),
        (THREAD.into(), json!("telegram:-42~t2")),
        (TASK_ID.into(), json!(12)),
    ]));
    assert_eq!(origin(&run), "telegram:-42");
    assert_eq!(thread(&run), "telegram:-42~t2");
    assert!(is_task(&run));
    assert_eq!(task_id(&run), Some(12));
}

pub(super) struct Tasks {
    path: PathBuf,
    edits: Arc<AsyncMutex<()>>,
    changed: Arc<Notify>,
    running: Mutex<HashMap<u64, RunningTask>>,
    failed_delivery: Mutex<HashSet<u64>>,
    reconcile: Mutex<Option<mpsc::UnboundedSender<oneshot::Sender<()>>>>,
}

struct RunningTask {
    origin: String,
    thread: Option<String>,
    created: i64,
    prompt: String,
    stop: watch::Sender<bool>,
    done: watch::Receiver<()>,
    active: bool,
}

impl Tasks {
    pub(super) fn open(path: PathBuf) -> io::Result<Self> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        TaskFile::read(&path)?;
        Ok(Self {
            path,
            edits: Arc::default(),
            changed: Arc::default(),
            running: Mutex::default(),
            failed_delivery: Mutex::default(),
            reconcile: Mutex::default(),
        })
    }

    pub(super) fn register(
        &self,
    ) -> (
        Registration<'_>,
        mpsc::UnboundedReceiver<oneshot::Sender<()>>,
    ) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let mut reconcile = self.reconcile.lock().unwrap();
        assert!(reconcile.is_none(), "Live already has a scheduler");
        *reconcile = Some(sender);
        (Registration(self), receiver)
    }

    pub(super) async fn reconcile(&self) {
        let (done, stopped) = oneshot::channel();
        let sent = self
            .reconcile
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|scheduler| scheduler.send(done).is_ok());
        if sent {
            let _ = stopped.await;
        }
    }

    async fn stop_unreachable(&self, outbox: &dyn Outbox) {
        let candidates = {
            let running = self.running.lock().unwrap();
            running
                .values()
                .map(|run| {
                    (
                        run.origin.clone(),
                        run.thread.clone(),
                        run.created,
                        run.stop.clone(),
                        run.done.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        let mut stopped = Vec::new();
        for (origin, thread, created, stop, done) in candidates {
            let target = thread.as_deref().unwrap_or(&origin);
            let destination = outbox.resolve_destination(&origin, target, created).await;
            if !outbox.accepts(&destination) {
                stop.send_replace(true);
                stopped.push(done);
            }
        }
        for mut done in stopped {
            let _ = done.changed().await;
        }
    }

    async fn read(&self) -> Result<TaskFile, BoxError> {
        let path = self.path.clone();
        Ok(task::spawn_blocking(move || TaskFile::read(&path)).await??)
    }

    pub(super) fn running_count(&self) -> usize {
        self.running
            .lock()
            .unwrap()
            .values()
            .filter(|task| task.active)
            .count()
    }

    pub(super) fn is_running(&self, id: u64) -> bool {
        self.running
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|task| task.active)
    }

    async fn edit<T: Send + 'static>(
        &self,
        edit: impl FnOnce(&Path, &mut TaskFile) -> Result<T, BoxError> + Send + 'static,
    ) -> Result<T, BoxError> {
        let in_process = self.edits.clone().lock_owned().await;
        let path = self.path.clone();
        let changed = self.changed.clone();
        task::spawn_blocking(move || {
            // Keep both locks through the rename, even if the caller drops its future.
            let _in_process = in_process;
            let file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(side_path(&path, ".lock"))?;
            file.lock()?;
            let result = edit(&path, &mut TaskFile::read(&path)?)?;
            changed.notify_one();
            Ok(result)
        })
        .await?
    }
}

pub(super) struct Registration<'a>(&'a Tasks);

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.0.reconcile.lock().unwrap().take();
    }
}

#[derive(Deserialize, Serialize)]
struct TaskFile {
    next_id: u64,
    tasks: Vec<Task>,
}

impl TaskFile {
    fn read(path: &Path) -> io::Result<Self> {
        match File::open(path) {
            Ok(file) => Ok(serde_json::from_reader(BufReader::new(file))?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self {
                next_id: 1,
                tasks: Vec::new(),
            }),
            Err(error) => Err(error),
        }
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        let temp = side_path(path, ".tmp");
        let write = || {
            let mut file = File::create(&temp)?;
            serde_json::to_writer(&mut file, self)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, path)
        };
        let result = write();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    fn remove(&mut self, id: u64) -> bool {
        let count = self.tasks.len();
        self.tasks.retain(|task| task.id != id);
        self.tasks.len() != count
    }
}

fn side_path(path: &Path, suffix: &str) -> PathBuf {
    let mut side = path.as_os_str().to_owned();
    side.push(suffix);
    side.into()
}

#[derive(Clone, Deserialize, Serialize)]
struct Task {
    id: u64,
    origin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thread: Option<String>,
    prompt: String,
    created: i64,
    start: Start,
    next: i64,
    every_minutes: Option<NonZeroU64>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Start {
    Now,
    At(i64),
    Delay(NonZeroU64),
}

/// A task occurrence active in this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningTaskSummary {
    /// Task ID in the shared schedule.
    pub id: u64,
    /// Tape that records the task's execution.
    pub tape: String,
    /// Conversation that receives the task result.
    pub origin: String,
    /// Topic tape that receives the result, or `None` if it uses the origin tape.
    pub thread: Option<String>,
    /// The task's saved instructions.
    pub prompt: String,
}

/// A scheduled task and its status relative to the process reading it.
#[derive(Debug, Serialize)]
pub struct TaskSnapshot {
    /// Task ID in the shared schedule.
    pub id: u64,
    /// Conversation that created the task and receives its result.
    pub origin: String,
    /// Destination topic tape. Legacy tasks default to the origin tape.
    pub thread: Option<String>,
    /// Instruction to run.
    pub prompt: String,
    /// How the task was scheduled: `now`, `at`, or `delay`.
    pub start: &'static str,
    /// Interval for a repeating task, in minutes.
    pub every_minutes: Option<NonZeroU64>,
    /// Time created, in Unix milliseconds.
    pub created: i64,
    /// Next scheduled time, in Unix milliseconds.
    pub next: i64,
    /// Whether this process is running the task.
    pub running: bool,
    /// Whether the supplied outbox accepts the task's origin.
    pub cancellable: bool,
    /// Whether an occurrence produced a result that still needs delivery.
    pub pending_delivery: bool,
    /// Whether the task tape already contains at least one recorded occurrence.
    pub has_history: bool,
}

/// Metadata for a task occurrence starting its model run.
#[derive(Debug, Clone)]
pub struct TaskRunInfo {
    /// Task ID in the shared schedule.
    pub id: u64,
    /// Conversation that created the task and receives its result.
    pub origin: String,
    /// Instruction to run.
    pub prompt: String,
    /// How the task was scheduled: `now`, `at`, or `delay`.
    pub start: &'static str,
    /// Interval for a repeating task, in minutes.
    pub every_minutes: Option<NonZeroU64>,
    /// Time created, in Unix milliseconds.
    pub created: i64,
    /// Next scheduled time, in Unix milliseconds.
    pub next: i64,
    /// Whether this occurrence resumed an interrupted earlier run.
    pub resumed: bool,
    /// Whether this process can cancel the task.
    pub cancellable: bool,
}

/// Terminal outcome reported for a started task occurrence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskOutcome {
    /// The model run finished normally.
    Completed,
    /// The model run returned an error.
    Failed(String),
    /// The task was explicitly cancelled while running.
    Cancelled,
    /// The occurrence stopped before completion (for example route loss or shutdown).
    Interrupted,
}

impl Start {
    fn as_str(self) -> &'static str {
        match self {
            Self::Now => "now",
            Self::At(_) => "at",
            Self::Delay(_) => "delay",
        }
    }
}

impl Task {
    fn schedule(&self, offset: UtcOffset) -> String {
        if let (Start::Now, Some(minutes)) = (self.start, self.every_minutes) {
            return format!("every {minutes} minutes");
        }
        let mut schedule = match self.start {
            Start::Now => "background".to_owned(),
            Start::At(at) => format!("at {}", offset.local(at)),
            Start::Delay(minutes) => format!("after {minutes} minutes"),
        };
        if let Some(minutes) = self.every_minutes {
            schedule.push_str(&format!(", every {minutes} minutes"));
        }
        schedule
    }

    fn frame(&self, offset: UtcOffset) -> String {
        let repeat = self.every_minutes.map_or_else(String::new, |minutes| {
            format!(", repeats every {minutes} minutes")
        });
        format!(
            "[Scheduled task #{}, created in {} at {}{repeat}] Do this now. Your final reply will be delivered to the owner in that conversation.\n\n{}",
            self.id,
            self.origin,
            offset.local(self.created),
            self.prompt
        )
    }

    fn resume_note(&self, offset: UtcOffset, has_prompt: bool) -> String {
        let mut note = format!(
            "[Cortana restarted at {} after this task (#{}) was interrupted.] Continue it from where you stopped. Tool calls that were cut off show as interrupted, so check what they already did before repeating them. Your final reply will be delivered to the owner in {}.",
            offset.local(now()),
            self.id,
            self.origin,
        );
        if !has_prompt {
            // The process can stop between writing the anchor and recording the input.
            note.push_str("\n\n");
            note.push_str(&self.prompt);
        }
        note
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    prompt: String,
    #[serde(default, deserialize_with = "present")]
    at: Option<String>,
    #[serde(default, deserialize_with = "present")]
    delay_minutes: Option<NonZeroU64>,
    #[serde(default, deserialize_with = "present")]
    every_minutes: Option<NonZeroU64>,
}

fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    value: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(value).map(Some)
}

impl Create {
    fn build(
        self,
        id: u64,
        run: &RunContext,
        now: i64,
        offset: UtcOffset,
    ) -> Result<Task, BoxError> {
        if self.prompt.trim().is_empty() {
            return Err("prompt must be a nonempty, self-contained instruction".into());
        }
        let every = self.every_minutes.map(minutes_ms).transpose()?;
        let (start, next) = match (self.at, self.delay_minutes) {
            (Some(_), Some(_)) => return Err("at and delay_minutes are mutually exclusive".into()),
            (Some(at), None) => {
                let at = offset
                    .parse_local(&at)
                    .ok_or("at must be a local date and time in YYYY-MM-DD HH:MM format")?;
                if at < now {
                    return Err(format!(
                        "at is in the past. Current time is {}.",
                        offset.local(now)
                    )
                    .into());
                }
                (Start::At(at), at)
            }
            (None, Some(delay)) => (Start::Delay(delay), after(now, minutes_ms(delay)?)?),
            (None, None) => (Start::Now, after(now, every.unwrap_or(0))?),
        };
        if let Some(every) = every {
            after(next, every)?;
        }
        Ok(Task {
            id,
            origin: origin(run).to_owned(),
            thread: Some(thread(run).to_owned()),
            prompt: self.prompt,
            created: now,
            start,
            next,
            every_minutes: self.every_minutes,
        })
    }
}

fn minutes_ms(minutes: NonZeroU64) -> Result<i64, BoxError> {
    i64::try_from(minutes.get())
        .ok()
        .and_then(|minutes| minutes.checked_mul(MINUTE_MS))
        .ok_or_else(|| TIME_RANGE.into())
}

fn after(stamp: i64, millis: i64) -> Result<i64, BoxError> {
    stamp.checked_add(millis).ok_or_else(|| TIME_RANGE.into())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct List {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cancel {
    id: NonZeroU64,
}

pub(super) fn tools(live: &Live) -> Vec<Arc<dyn Tool>> {
    let create = live.clone();
    let list = live.clone();
    let cancel = live.clone();
    vec![
        tool(
            "task_create",
            "Schedule a task. Give it a self-contained prompt because it runs without this conversation's context. Use at for a local date and time, delay_minutes for a delay, or neither for a background run. With every_minutes alone it starts in one interval. The final reply goes to the original conversation.",
            json!({"type":"object", "additionalProperties":false, "required":["prompt"], "properties":{
                "prompt":{"type":"string", "description":"Self-contained instructions for the task."},
                "at":{"type":"string", "description":"Local date and time as YYYY-MM-DD HH:MM. Cannot be combined with delay_minutes."},
                "delay_minutes":{"type":"integer", "minimum":1},
                "every_minutes":{"type":"integer", "minimum":1}
            }}),
            move |ctx, args| {
                let live = create.clone();
                async move {
                    let request: Create = serde_json::from_value(args)?;
                    let offset = live.0.clock.0;
                    live.0
                        .tasks
                        .edit(move |path, file| {
                            let task = request.build(file.next_id, &ctx.run, now(), offset)?;
                            file.next_id = task.id.checked_add(1).ok_or("Task ids exhausted")?;
                            let result = json!({"id":task.id, "next_run":offset.local(task.next)});
                            file.tasks.push(task);
                            file.write(path)?;
                            Ok(result.to_string())
                        })
                        .await
                }
            },
        ),
        tool(
            "task_list",
            "List tasks with their origin, schedule, next local run time, running status, and prompt.",
            json!({"type":"object", "additionalProperties":false, "properties":{}}),
            move |_, args| {
                let live = list.clone();
                async move {
                    serde_json::from_value::<List>(args)?;
                    let file = live.0.tasks.read().await?;
                    let offset = live.0.clock.0;
                    let running = live.0.tasks.running.lock().unwrap();
                    let tasks: Vec<_> = file.tasks.iter().map(|task| json!({
                        "id":task.id, "origin":task.origin, "schedule":task.schedule(offset),
                        "next_run":offset.local(task.next), "running":running.contains_key(&task.id), "prompt":task.prompt
                    })).collect();
                    Ok(serde_json::to_string(&tasks)?)
                }
            },
        ),
        tool(
            "task_cancel",
            "Cancel a task by id. This stops a local run in progress, or only removes future occurrences if the task cancels itself.",
            json!({"type":"object", "additionalProperties":false, "required":["id"], "properties":{"id":{"type":"integer", "minimum":1}}}),
            move |ctx, args| {
                let live = cancel.clone();
                async move {
                    let id = serde_json::from_value::<Cancel>(args)?.id.get();
                    let abort = ctx.run.tape.name() != task_tape(id);
                    if !live.cancel(id, abort, None).await? {
                        return Err(format!("Task #{id} was not found").into());
                    }
                    Ok(format!("Cancelled task #{id}."))
                }
            },
        ),
    ]
}

/// Return the dedicated tape name that stores a scheduled task's occurrences.
pub fn task_tape(id: u64) -> String {
    format!("cortana:task:{id}")
}

enum Occurrence {
    Fresh,
    Finished,
    Undelivered(PendingReply),
    Completed(Option<String>),
    Interrupted {
        scheduled: Option<i64>,
        has_prompt: bool,
    },
}

struct PendingReply {
    id: u64,
    at: u64,
    text: Option<String>,
}

impl PendingReply {
    fn read(entry: &TapeEntry, data: &Value) -> Result<Self, BoxError> {
        Ok(Self {
            id: entry.id,
            at: entry.at,
            text: serde_json::from_value(data.clone())?,
        })
    }
}

struct TaskHistory {
    current: Occurrence,
    earlier_replies: Vec<PendingReply>,
}

impl TaskHistory {
    async fn read(tape: &Tape, task_id: u64, recover: bool) -> Result<Self, BoxError> {
        let entries = tape.entries().await?;
        let Some(anchor) = entries.iter().rposition(
            |entry| matches!(&entry.kind, EntryKind::Anchor { name, .. } if name == TASK_ANCHOR),
        ) else {
            return Ok(Self {
                current: Occurrence::Fresh,
                earlier_replies: Vec::new(),
            });
        };
        let scheduled = entries[anchor]
            .meta
            .get("scheduled_at")
            .and_then(Value::as_i64);
        let current = Occurrence::read(&entries[anchor + 1..], task_id, scheduled)?;
        let earlier_replies = if recover {
            Self::earlier_replies(&entries, anchor)?
        } else {
            Vec::new()
        };
        Ok(Self {
            current,
            earlier_replies,
        })
    }

    fn earlier_replies(
        entries: &[TapeEntry],
        anchor: usize,
    ) -> Result<Vec<PendingReply>, BoxError> {
        let mut pending = BTreeMap::new();
        let mut current = None;
        for (index, entry) in entries.iter().enumerate() {
            match &entry.kind {
                EntryKind::Anchor { name, .. } if name == TASK_ANCHOR => current = None,
                EntryKind::Event { name, data } if name == TASK_REPLY && index < anchor => {
                    pending.insert(entry.id, PendingReply::read(entry, data)?);
                    current = Some(entry.id);
                }
                EntryKind::Event { name, data } if name == TASK_DELIVERED => {
                    if let Some(id) = data.as_u64().or_else(|| current.take()) {
                        pending.remove(&id);
                    }
                }
                _ => (),
            }
        }
        Ok(pending.into_values().collect())
    }

    fn pending_delivery(&self) -> bool {
        match &self.current {
            Occurrence::Undelivered(reply) if reply.text.is_some() => true,
            Occurrence::Completed(Some(_)) => true,
            _ => self
                .earlier_replies
                .iter()
                .any(|reply| reply.text.is_some()),
        }
    }
}

impl Occurrence {
    fn read(entries: &[TapeEntry], task_id: u64, scheduled: Option<i64>) -> Result<Self, BoxError> {
        let mut reply = None;
        let mut finished = None;
        let mut last_message = None;
        let mut has_prompt = false;
        for entry in entries {
            match &entry.kind {
                EntryKind::Event { name, data } => match name.as_str() {
                    TASK_DELIVERED if data.is_null() => return Ok(Self::Finished),
                    TASK_REPLY => reply = Some((entry, data)),
                    "run" => finished = Some(data),
                    _ => (),
                },
                EntryKind::Message(message) => {
                    has_prompt |= matches!(message, Message::User(_));
                    last_message = Some(message);
                }
                _ => (),
            }
        }
        if let Some((entry, data)) = reply {
            return Ok(Self::Undelivered(PendingReply::read(entry, data)?));
        }
        if scheduled.is_none() && finished.is_some() {
            // Older anchors predate result recovery from the kernel's run event.
            return Ok(Self::Finished);
        }
        if let Some(error) = finished.and_then(|run| run["error"].as_str()) {
            return Ok(Self::Completed(Some(failed_reply(task_id, error))));
        }
        if scheduled.is_some()
            && let Some(Message::Assistant(message)) = last_message
            && message.tool_calls.is_empty()
        {
            // The final answer may be durable even if stop arrived before the run event.
            return Ok(Self::Completed(final_reply(task_id, &message.content)));
        }
        Ok(Self::Interrupted {
            scheduled,
            has_prompt,
        })
    }
}

impl Live {
    /// Snapshot active task occurrences in this process by task ID without reading disk.
    pub fn running_tasks(&self) -> Vec<RunningTaskSummary> {
        let mut tasks: Vec<_> = self
            .0
            .tasks
            .running
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, run)| run.active)
            .map(|(&id, run)| RunningTaskSummary {
                id,
                tape: task_tape(id),
                origin: run.origin.clone(),
                thread: run.thread.clone(),
                prompt: run.prompt.clone(),
            })
            .collect();
        tasks.sort_unstable_by_key(|task| task.id);
        tasks
    }

    /// List tasks for all origins, ordered by next run and then ID.
    pub async fn tasks(
        &self,
        outbox: &dyn Outbox,
        agent: &Agent,
    ) -> Result<Vec<TaskSnapshot>, BoxError> {
        let file = self.0.tasks.read().await?;
        let mut tasks = Vec::with_capacity(file.tasks.len());
        for task in file.tasks {
            let history = TaskHistory::read(&agent.tape(task_tape(task.id)), task.id, true).await?;
            let running = self.is_task_running(task.id);
            let target = task.thread.as_deref().unwrap_or(&task.origin);
            let dest = outbox
                .resolve_destination(&task.origin, target, task.created)
                .await;
            tasks.push(TaskSnapshot {
                id: task.id,
                cancellable: outbox.accepts(&dest) || outbox.accepts(&task.origin),
                origin: task.origin,
                thread: task.thread,
                prompt: task.prompt,
                start: task.start.as_str(),
                every_minutes: task.every_minutes,
                created: task.created,
                next: task.next,
                running,
                pending_delivery: history.pending_delivery(),
                has_history: !matches!(history.current, Occurrence::Fresh),
            });
        }
        tasks.sort_by_key(|task| (task.next, task.id));
        Ok(tasks)
    }

    /// Cancel a task accepted by the outbox, stopping any local run of it.
    ///
    /// Returns false if the task is missing and an error if its origin is not accepted.
    pub async fn cancel_task(&self, id: u64, outbox: Arc<dyn Outbox>) -> Result<bool, BoxError> {
        self.cancel(id, true, Some(outbox)).await
    }

    async fn cancel(
        &self,
        id: u64,
        abort: bool,
        outbox: Option<Arc<dyn Outbox>>,
    ) -> Result<bool, BoxError> {
        let resolved_dest = if let Some(outbox) = &outbox {
            let info = self
                .0
                .tasks
                .read()
                .await
                .ok()
                .and_then(|file| file.tasks.into_iter().find(|task| task.id == id))
                .map(|task| (task.origin, task.thread, task.created))
                .or_else(|| {
                    self.0
                        .tasks
                        .running
                        .lock()
                        .unwrap()
                        .get(&id)
                        .map(|run| (run.origin.clone(), run.thread.clone(), run.created))
                });
            if let Some((origin, thread, created)) = info {
                let target = thread.as_deref().unwrap_or(&origin);
                Some(outbox.resolve_destination(&origin, target, created).await)
            } else {
                None
            }
        } else {
            None
        };
        let live = self.clone();
        self.0.tasks.edit(move |path, file| {
            let mut running = live.0.tasks.running.lock().unwrap();
            let run = running.get_mut(&id);
            let origin = file.tasks.iter().find(|task| task.id == id)
                .map(|task| task.origin.as_str())
                .or(run.as_deref().map(|task| task.origin.as_str()));
            if let (Some(outbox), Some(origin)) = (&outbox, origin)
                && !outbox.accepts(origin)
                && !resolved_dest
                    .as_deref()
                    .is_some_and(|dest| outbox.accepts(dest))
            {
                return Err(format!("Task #{id} belongs to another conversation. Ask Cortana there to cancel it.").into());
            }
            let mut cancelled = file.remove(id);
            if cancelled {
                file.write(path)?;
                live.0.tasks.failed_delivery.lock().unwrap().remove(&id);
            }
            if abort && let Some(run) = run {
                run.active = false;
                run.stop.send_replace(true);
                cancelled = true;
            }
            drop(running);
            if cancelled && abort && let Some(callback) = live.0.task_cancelled.get() {
                callback(id);
            }
            Ok(cancelled)
        }).await
    }

    pub(super) async fn run_tasks(
        &self,
        agent: Arc<Agent>,
        outbox: Arc<dyn Outbox>,
        workers: &mut JoinSet<()>,
        mut updates: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
    ) {
        let mut recover = true;
        let mut recover_when_idle = HashSet::new();
        self.0.tasks.failed_delivery.lock().unwrap().clear();
        loop {
            let mut wait = RECHECK;
            match self.0.tasks.read().await {
                Ok(file) => {
                    let mut accepted_tasks = Vec::with_capacity(file.tasks.len());
                    for task in file.tasks {
                        let target = task.thread.as_deref().unwrap_or(&task.origin);
                        let dest = outbox
                            .resolve_destination(&task.origin, target, task.created)
                            .await;
                        let accepted = outbox.accepts(&dest);
                        accepted_tasks.push((task, accepted));
                    }
                    let now = now();
                    let mut running = self.0.tasks.running.lock().unwrap();
                    let failed = self.0.tasks.failed_delivery.lock().unwrap();
                    for (task, accepted) in accepted_tasks {
                        if !accepted || failed.contains(&task.id) {
                            recover_when_idle.remove(&task.id);
                            continue;
                        }
                        let recover_task = recover || recover_when_idle.contains(&task.id);
                        let Entry::Vacant(entry) = running.entry(task.id) else {
                            if recover_task {
                                recover_when_idle.insert(task.id);
                            }
                            continue;
                        };
                        recover_when_idle.remove(&task.id);
                        let delay = task.next.saturating_sub(now);
                        if delay > 0 {
                            wait = wait.min(Duration::from_millis(delay as u64));
                            if !recover_task {
                                continue;
                            }
                        }
                        let id = task.id;
                        let (stop, mut stopping) = watch::channel(false);
                        let (finished, done) = watch::channel(());
                        let flight = Flight {
                            live: self.clone(),
                            id,
                            observed: false,
                            outcome: None,
                            _finished: finished,
                        };
                        let (agent, outbox) = (agent.clone(), outbox.clone());
                        entry.insert(RunningTask {
                            origin: task.origin.clone(),
                            thread: task.thread.clone(),
                            created: task.created,
                            prompt: task.prompt.clone(),
                            stop,
                            done,
                            active: false,
                        });
                        workers.spawn(async move {
                            let mut flight = flight;
                            let channel = channel(&task.origin).to_owned();
                            let result = flight
                                .live
                                .clone()
                                .run_task(
                                    task,
                                    &agent,
                                    &*outbox,
                                    &mut stopping,
                                    recover_task,
                                    &mut flight,
                                )
                                .await;
                            if let Err(error) = result {
                                if let Some(task) =
                                    flight.live.0.tasks.running.lock().unwrap().get_mut(&id)
                                {
                                    task.active = false;
                                }
                                flight.notify_end(TaskOutcome::Failed(error.to_string()));
                                tracing::error!(id, channel, "Could not process scheduled task");
                                tokio::select! {
                                    _ = stopping.wait_for(|stop| *stop) => (),
                                    _ = time::sleep(RECHECK) => (),
                                }
                            }
                        });
                    }
                    recover_when_idle.retain(|id| running.contains_key(id));
                    recover = false;
                }
                Err(_) => tracing::error!("Could not read scheduled tasks"),
            }
            tokio::select! {
                biased;
                Some(done) = updates.recv() => {
                    self.0.tasks.stop_unreachable(&*outbox).await;
                    self.0.tasks.failed_delivery.lock().unwrap().clear();
                    recover = true;
                    let _ = done.send(());
                }
                _ = self.0.tasks.changed.notified() => (),
                Some(result) = workers.join_next() => {
                    if let Err(error) = result && !error.is_cancelled() {
                        tracing::error!("Scheduled task worker failed");
                    }
                }
                _ = time::sleep(wait) => (),
            }
        }
    }

    async fn run_task(
        &self,
        task: Task,
        agent: &Agent,
        outbox: &dyn Outbox,
        stopping: &mut watch::Receiver<bool>,
        recover: bool,
        flight: &mut Flight,
    ) -> Result<(), BoxError> {
        let id = task.id;
        let tape = agent.tape(task_tape(id));
        let history = TaskHistory::read(&tape, id, recover).await?;
        let mut occurrence = history.current;
        if matches!(occurrence, Occurrence::Finished) && task.every_minutes.is_none() {
            self.remove_finished_task(id, stopping).await;
            return Ok(());
        }
        if task.every_minutes.is_some()
            && !recover
            && matches!(occurrence, Occurrence::Undelivered(_))
        {
            // A repeat can run again on schedule while an earlier result waits for reconciliation.
            occurrence = Occurrence::Finished;
        }
        let fresh = matches!(occurrence, Occurrence::Fresh | Occurrence::Finished);
        if fresh && task.next > now() && history.earlier_replies.is_empty() {
            return Ok(());
        }

        let Some(task) = self
            .0
            .tasks
            .read()
            .await?
            .tasks
            .into_iter()
            .find(|task| task.id == id)
        else {
            return Ok(());
        };
        let target = task.thread.as_deref().unwrap_or(&task.origin);
        let run_origin = outbox
            .resolve_destination(&task.origin, target, task.created)
            .await;
        if !outbox.accepts(&run_origin) {
            return Ok(());
        }
        {
            // Cancellation clears the active flag and signals stop under this lock.
            let mut running = self.0.tasks.running.lock().unwrap();
            if *stopping.borrow() {
                return Ok(());
            }
            if let Some(run) = running.get_mut(&id) {
                run.origin.clone_from(&task.origin);
                run.thread.clone_from(&task.thread);
                run.created = task.created;
                run.prompt.clone_from(&task.prompt);
                run.active = true;
            }
        }
        for pending in history.earlier_replies {
            if let Some(observer) = self.0.task_observer.get() {
                observer.on_reply(id, pending.id);
            }
            self.deliver(&task, agent, outbox, stopping, pending, false)
                .await?;
        }
        if fresh && task.next > now() {
            return Ok(());
        }

        let reply = match occurrence {
            Occurrence::Undelivered(reply) => reply,
            Occurrence::Completed(text) => Self::save_reply(&tape, text).await?,
            occurrence => {
                let _task_turn = tokio::select! {
                    biased;
                    _ = stopping.wait_for(|stop| *stop) => return Ok(()),
                    turn = self.0.activity.turn(tape.name(), false) => turn,
                };
                let offset = self.0.clock.0;
                let resumed = matches!(occurrence, Occurrence::Interrupted { .. });
                let (scheduled, prompt) = if let Occurrence::Interrupted {
                    scheduled,
                    has_prompt,
                } = occurrence
                {
                    (scheduled, task.resume_note(offset, has_prompt))
                } else {
                    // Record the occurrence before advancing the recurring schedule.
                    tape.append(
                        EntryKind::Anchor {
                            name: TASK_ANCHOR.into(),
                            state: Value::Null,
                        },
                        json!({"scheduled_at": task.next}),
                    )
                    .await?;
                    (Some(task.next), task.frame(offset))
                };
                if let (Some(minutes), Some(scheduled)) = (task.every_minutes, scheduled) {
                    self.advance(id, minutes, scheduled).await?;
                }
                let mut event_sink = self.0.task_observer.get().and_then(|observer| {
                    flight.observed = true;
                    observer.on_start(&TaskRunInfo {
                        id: task.id,
                        origin: task.origin.clone(),
                        prompt: task.prompt.clone(),
                        start: task.start.as_str(),
                        every_minutes: task.every_minutes,
                        created: task.created,
                        next: task.next,
                        resumed,
                        cancellable: true,
                    })
                });
                let mut options = RunOptions {
                    state: Arc::new(Map::from_iter([
                        (ORIGIN.to_owned(), json!(run_origin)),
                        (TASK_ID.to_owned(), json!(task.id)),
                        (
                            THREAD.to_owned(),
                            json!(task.thread.as_deref().unwrap_or(&task.origin)),
                        ),
                    ])),
                    ..Default::default()
                };
                if let Some(sink) = event_sink.as_deref_mut() {
                    options.on_event = Some(sink);
                }
                let text = tokio::select! {
                    biased;
                    _ = stopping.wait_for(|stop| *stop) => return Ok(()),
                    result = agent.run(&tape, &prompt, options) => {
                        flight.outcome = Some(match &result {
                            Ok(_) => TaskOutcome::Completed,
                            Err(error) => TaskOutcome::Failed(error.to_string()),
                        });
                        task_reply(id, result)
                    }
                };
                drop(event_sink);
                Self::save_reply(&tape, text).await?
            }
        };
        if let Some(observer) = self.0.task_observer.get() {
            observer.on_reply(id, reply.id);
        }
        let delivered = self
            .deliver(&task, agent, outbox, stopping, reply, true)
            .await?;
        if delivered && task.every_minutes.is_none() {
            self.remove_finished_task(id, stopping).await;
        }
        Ok(())
    }

    async fn save_reply(tape: &Tape, text: Option<String>) -> Result<PendingReply, BoxError> {
        let entry = tape.event(TASK_REPLY, json!(text)).await?;
        Ok(PendingReply {
            id: entry.id,
            at: entry.at,
            text,
        })
    }

    async fn deliver(
        &self,
        task: &Task,
        agent: &Agent,
        outbox: &dyn Outbox,
        stopping: &mut watch::Receiver<bool>,
        reply: PendingReply,
        current: bool,
    ) -> Result<bool, BoxError> {
        let id = task.id;
        let tape = agent.tape(task_tape(id));
        let mut delivered_channel = None;
        if let Some(content) = reply.text {
            let target = task.thread.as_deref().unwrap_or(&task.origin);
            let _turn = tokio::select! {
                biased;
                _ = stopping.wait_for(|stop| *stop) => return Ok(false),
                turn = self.0.activity.turn(target, false) => turn,
            };
            let target_channel = outbox
                .resolve_destination(&task.origin, target, task.created)
                .await;
            if !outbox.accepts(&target_channel) {
                return Ok(false);
            }
            let destination = agent.tape(target);
            let meta = json!({
                "source": "task",
                "task_id": id,
                "task_reply_id": reply.id,
                "channel": target_channel,
            });
            if !destination.entries().await?.iter().any(|entry| {
                (entry.meta["source"] == "task"
                    && entry.meta["task_id"] == id
                    && entry.meta["task_reply_id"] == reply.id)
                    || (entry.at >= reply.at
                        && entry.meta["source"] == "task"
                        && entry.meta["task_id"].is_null()
                        && matches!(
                            &entry.kind,
                            EntryKind::Message(Message::Assistant(message))
                                if message.content == content
                        ))
            }) {
                let message = Message::Assistant(AssistantMessage {
                    content: content.clone(),
                    ..Default::default()
                });
                destination
                    .append(EntryKind::Message(message), meta)
                    .await?;
            }
            let result = tokio::select! {
                biased;
                _ = stopping.wait_for(|stop| *stop) => return Ok(false),
                result = outbox.send(&target_channel, target, &content) => result,
            };
            if result.is_err() {
                if task.every_minutes.is_none() {
                    self.0.tasks.failed_delivery.lock().unwrap().insert(id);
                }
                tracing::warn!(
                    id,
                    channel = channel(&target_channel),
                    "Scheduled task delivery failed"
                );
                tape.event(TASK_DELIVERY_FAILED, json!(reply.id)).await?;
                return Ok(false);
            }
            delivered_channel = Some((target_channel, target.to_owned()));
        }
        let marker = if current {
            Value::Null
        } else {
            json!(reply.id)
        };
        let delivered_meta = match delivered_channel {
            Some((channel, thread)) => json!({
                "channel": channel,
                "thread": thread,
                "task_reply_id": reply.id,
            }),
            None => Value::Null,
        };
        tape.append(
            EntryKind::Event {
                name: TASK_DELIVERED.into(),
                data: marker,
            },
            delivered_meta,
        )
        .await?;
        Ok(true)
    }

    async fn advance(&self, id: u64, minutes: NonZeroU64, scheduled: i64) -> Result<(), BoxError> {
        self.0
            .tasks
            .edit(move |path, file| {
                if let Some(task) = file
                    .tasks
                    .iter_mut()
                    .find(|task| task.id == id && task.next == scheduled)
                {
                    let now = now();
                    let period = minutes_ms(minutes)?;
                    let elapsed = i128::from(now) - i128::from(scheduled);
                    task.next = after(now, period - elapsed.rem_euclid(i128::from(period)) as i64)?;
                    file.write(path)?;
                }
                Ok(())
            })
            .await
    }

    async fn remove_finished_task(&self, id: u64, stopping: &mut watch::Receiver<bool>) {
        // Retry failed cleanup without repeating work or delivery.
        while self
            .0
            .tasks
            .edit(move |path, file| {
                if file.remove(id) {
                    file.write(path)?;
                }
                Ok(())
            })
            .await
            .is_err()
        {
            tracing::error!(id, "Could not remove completed scheduled task");
            tokio::select! {
                _ = stopping.wait_for(|stop| *stop) => return,
                _ = time::sleep(RECHECK) => (),
            }
        }
    }
}

fn task_reply(
    id: u64,
    result: Result<cortana_core::RunOutput, cortana_core::Error>,
) -> Option<String> {
    match result {
        Ok(output) => final_reply(id, &output.text),
        Err(error) => Some(failed_reply(id, &error.to_string())),
    }
}

fn final_reply(id: u64, text: &str) -> Option<String> {
    (!text.trim().is_empty()).then(|| format!("[Task #{id}] {text}"))
}

fn failed_reply(id: u64, message: &str) -> String {
    let detail: String = message
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect();
    format!("[Task #{id}] failed: {detail}")
}

fn channel(origin: &str) -> &str {
    origin.split(':').next().unwrap_or("unknown")
}

struct Flight {
    live: Live,
    id: u64,
    observed: bool,
    outcome: Option<TaskOutcome>,
    _finished: watch::Sender<()>,
}

impl Flight {
    fn notify_end(&mut self, outcome: TaskOutcome) {
        if self.observed {
            self.observed = false;
            self.outcome = None;
            if let Some(observer) = self.live.0.task_observer.get() {
                observer.on_end(self.id, outcome);
            }
        }
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        let was_active = self
            .live
            .0
            .tasks
            .running
            .lock()
            .unwrap()
            .remove(&self.id)
            .is_some_and(|run| run.active);
        if self.observed {
            let outcome = self.outcome.take().unwrap_or(if was_active {
                TaskOutcome::Interrupted
            } else {
                TaskOutcome::Cancelled
            });
            self.notify_end(outcome);
        }
    }
}
