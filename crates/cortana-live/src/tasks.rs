use std::{
    collections::{HashMap, hash_map::Entry},
    fs::{self, File, OpenOptions},
    io::{self, BufReader},
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use cortana_core::{
    Agent, AssistantMessage, BoxError, EntryKind, Message, RunContext, RunOptions, Tape, Tool, tool,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value, json};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify},
    task::{self, AbortHandle, JoinSet},
    time,
};

use crate::{
    Live, Outbox, UtcOffset,
    clock::{MINUTE_MS, now},
};

const RECHECK: Duration = Duration::from_secs(60);
const ORIGIN: &str = "cortana.live.origin";
const TIME_RANGE: &str = "Task schedule is out of range";
const TASK_ANCHOR: &str = "task";
const TASK_REPLY: &str = "task_reply";
const TASK_DELIVERED: &str = "task_delivered";

/// The conversation this run serves. Task runs use the original conversation;
/// other runs use their own tape name.
pub fn origin(run: &RunContext) -> &str {
    run.state
        .get(ORIGIN)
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
    run.tape = cortana_core::Tape::new(
        "cortana:task:12",
        Arc::new(cortana_core::InMemoryTapeStore::default()),
    );
    run.state = Arc::new(Map::from_iter([(ORIGIN.into(), json!("telegram:-42"))]));
    assert_eq!(origin(&run), "telegram:-42");
}

pub(super) struct Tasks {
    path: PathBuf,
    edits: Arc<AsyncMutex<()>>,
    changed: Arc<Notify>,
    running: Mutex<HashMap<u64, RunningTask>>,
}

struct RunningTask {
    origin: String,
    abort: AbortHandle,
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
        })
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

/// A scheduled task and its status relative to the process reading it.
#[derive(Debug, Serialize)]
pub struct TaskSnapshot {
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
    /// Whether this process is running the task.
    pub running: bool,
    /// Whether the supplied outbox accepts the task's origin.
    pub cancellable: bool,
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
    fn build(self, id: u64, origin: String, now: i64, offset: UtcOffset) -> Result<Task, BoxError> {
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
            origin,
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
                    let origin = origin(&ctx.run).to_owned();
                    let offset = live.0.clock.0;
                    live.0
                        .tasks
                        .edit(move |path, file| {
                            let task = request.build(file.next_id, origin, now(), offset)?;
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

fn task_tape(id: u64) -> String {
    format!("cortana:task:{id}")
}

enum Occurrence {
    Fresh,
    Finished,
    Undelivered(Option<String>),
    Interrupted { has_prompt: bool },
}

impl Occurrence {
    async fn read(tape: &Tape) -> Result<Self, BoxError> {
        let entries = tape.entries().await?;
        let Some(anchor) = entries.iter().rposition(
            |entry| matches!(&entry.kind, EntryKind::Anchor { name, .. } if name == TASK_ANCHOR),
        ) else {
            return Ok(Self::Fresh);
        };

        let mut reply = None;
        let mut finished = false;
        let mut has_prompt = false;
        for entry in &entries[anchor + 1..] {
            match &entry.kind {
                EntryKind::Event { name, data } => match name.as_str() {
                    TASK_DELIVERED => return Ok(Self::Finished),
                    TASK_REPLY => reply = Some(data),
                    "run" => finished = true,
                    _ => (),
                },
                EntryKind::Message(Message::User(_)) => has_prompt = true,
                _ => (),
            }
        }
        if let Some(data) = reply {
            return Ok(Self::Undelivered(serde_json::from_value(data.clone())?));
        }
        // A kernel run event alone is the completion record for older tasks.
        Ok(if finished {
            Self::Finished
        } else {
            Self::Interrupted { has_prompt }
        })
    }
}

impl Live {
    /// List tasks for all origins, ordered by next run and then ID.
    pub async fn tasks(&self, outbox: &dyn Outbox) -> Result<Vec<TaskSnapshot>, BoxError> {
        let file = self.0.tasks.read().await?;
        let running = self.0.tasks.running.lock().unwrap();
        let mut tasks = file
            .tasks
            .into_iter()
            .map(|task| TaskSnapshot {
                id: task.id,
                cancellable: outbox.accepts(&task.origin),
                origin: task.origin,
                prompt: task.prompt,
                start: match task.start {
                    Start::Now => "now",
                    Start::At(_) => "at",
                    Start::Delay(_) => "delay",
                },
                every_minutes: task.every_minutes,
                created: task.created,
                next: task.next,
                running: running.get(&task.id).is_some_and(|task| task.active),
            })
            .collect::<Vec<_>>();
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
        let live = self.clone();
        self.0.tasks.edit(move |path, file| {
            let running = live.0.tasks.running.lock().unwrap();
            let run = running.get(&id);
            let origin = file.tasks.iter().find(|task| task.id == id)
                .map(|task| task.origin.as_str())
                .or(run.map(|task| task.origin.as_str()));
            if let (Some(outbox), Some(origin)) = (&outbox, origin)
                && !outbox.accepts(origin)
            {
                return Err(format!("Task #{id} belongs to another conversation. Ask Cortana there to cancel it.").into());
            }
            let mut cancelled = file.remove(id);
            if cancelled {
                file.write(path)?;
            }
            if abort && let Some(run) = run {
                run.abort.abort();
                cancelled = true;
            }
            Ok(cancelled)
        }).await
    }

    pub(super) async fn run_tasks(
        &self,
        agent: Arc<Agent>,
        outbox: Arc<dyn Outbox>,
        workers: &mut JoinSet<()>,
    ) {
        let mut startup = true;
        loop {
            let mut wait = RECHECK;
            match self.0.tasks.read().await {
                Ok(file) => {
                    let now = now();
                    let mut running = self.0.tasks.running.lock().unwrap();
                    for task in file.tasks {
                        if !outbox.accepts(&task.origin) {
                            continue;
                        }
                        let Entry::Vacant(entry) = running.entry(task.id) else {
                            continue;
                        };
                        let delay = task.next.saturating_sub(now);
                        if delay > 0 {
                            wait = wait.min(Duration::from_millis(delay as u64));
                            if !startup {
                                continue;
                            }
                        }
                        let id = task.id;
                        let flight = Flight {
                            live: self.clone(),
                            id,
                        };
                        let (agent, outbox) = (agent.clone(), outbox.clone());
                        let origin = task.origin.clone();
                        let abort = workers.spawn(async move {
                            let flight = flight;
                            if let Err(error) = flight.live.run_task(task, &agent, &outbox).await {
                                if let Some(task) =
                                    flight.live.0.tasks.running.lock().unwrap().get_mut(&id)
                                {
                                    task.active = false;
                                }
                                tracing::error!(id, %error, "Could not process scheduled task");
                                time::sleep(RECHECK).await;
                            }
                        });
                        entry.insert(RunningTask {
                            origin,
                            abort,
                            active: false,
                        });
                    }
                    startup = false;
                }
                Err(error) => tracing::error!(%error, "Could not read scheduled tasks"),
            }
            tokio::select! {
                _ = self.0.tasks.changed.notified() => (),
                _ = time::sleep(wait) => (),
                Some(result) = workers.join_next() => {
                    if let Err(error) = result && !error.is_cancelled() {
                        tracing::error!(%error, "Scheduled task worker failed");
                    }
                }
            }
        }
    }

    async fn run_task(
        &self,
        task: Task,
        agent: &Agent,
        outbox: &Arc<dyn Outbox>,
    ) -> Result<(), BoxError> {
        let id = task.id;
        let tape = agent.tape(task_tape(id));
        let occurrence = Occurrence::read(&tape).await?;
        if matches!(occurrence, Occurrence::Finished) && task.every_minutes.is_none() {
            // A one-shot can still be in the queue after its delivery was recorded.
            self.remove_finished_task(id).await;
            return Ok(());
        }
        let fresh = matches!(occurrence, Occurrence::Fresh | Occurrence::Finished);
        if fresh && task.next > now() {
            return Ok(());
        }

        let task_turn = if matches!(occurrence, Occurrence::Undelivered(_)) {
            None
        } else {
            Some(self.0.activity.turn(tape.name(), false).await)
        };
        let dest = outbox.clone();
        let Some(task) = self
            .0
            .tasks
            .edit(move |path, file| {
                let Some(task) = file
                    .tasks
                    .iter_mut()
                    .find(|task| task.id == id && dest.accepts(&task.origin))
                else {
                    return Ok(None);
                };
                let selected = task.clone();
                if fresh {
                    let now = now();
                    if task.next > now {
                        return Ok(None);
                    }
                    if let Some(minutes) = task.every_minutes {
                        let period = minutes_ms(minutes)?;
                        let elapsed = i128::from(now) - i128::from(task.next);
                        task.next = after(now, period - (elapsed % i128::from(period)) as i64)?;
                        file.write(path)?;
                    }
                }
                Ok(Some(selected))
            })
            .await?
        else {
            return Ok(());
        };

        if let Some(run) = self.0.tasks.running.lock().unwrap().get_mut(&id) {
            run.active = true;
        }
        let text = match occurrence {
            Occurrence::Undelivered(text) => text,
            occurrence => {
                let offset = self.0.clock.0;
                let prompt = if let Occurrence::Interrupted { has_prompt } = occurrence {
                    task.resume_note(offset, has_prompt)
                } else {
                    tape.handoff(TASK_ANCHOR, Value::Null).await?;
                    task.frame(offset)
                };
                let options = RunOptions {
                    state: Arc::new(Map::from_iter([(ORIGIN.to_owned(), json!(task.origin))])),
                    ..Default::default()
                };
                let text = task_reply(id, agent.run(&tape, &prompt, options).await);
                tape.event(TASK_REPLY, json!(text)).await?;
                text
            }
        };
        // Release the task tape before waiting for the origin or a pending manual sleep.
        drop(task_turn);
        if let Some(content) = text {
            let _turn = self.0.activity.turn(&task.origin, false).await;
            let origin = agent.tape(task.origin.as_str());
            let message = Message::Assistant(AssistantMessage {
                content: content.clone(),
                ..Default::default()
            });
            origin
                .append(EntryKind::Message(message), json!({"source":"task"}))
                .await?;
            if let Err(error) = outbox.send(&task.origin, &content).await {
                tracing::warn!(id, %error, "Scheduled task delivery failed");
            }
        }
        tape.event(TASK_DELIVERED, Value::Null).await?;
        if task.every_minutes.is_none() {
            self.remove_finished_task(id).await;
        }
        Ok(())
    }

    async fn remove_finished_task(&self, id: u64) {
        // Retry failed cleanup without repeating work or delivery.
        while let Err(error) = self
            .0
            .tasks
            .edit(move |path, file| {
                if file.remove(id) {
                    file.write(path)?;
                }
                Ok(())
            })
            .await
        {
            tracing::error!(id, %error, "Could not remove completed scheduled task");
            time::sleep(RECHECK).await;
        }
    }
}

fn task_reply(
    id: u64,
    result: Result<cortana_core::RunOutput, cortana_core::Error>,
) -> Option<String> {
    match result {
        Ok(output) if output.text.trim().is_empty() => None,
        Ok(output) => Some(format!("[Task #{id}] {}", output.text)),
        Err(error) => {
            let detail: String = error
                .to_string()
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect();
            Some(format!("[Task #{id}] failed: {detail}"))
        }
    }
}

struct Flight {
    live: Live,
    id: u64,
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.live.0.tasks.running.lock().unwrap().remove(&self.id);
    }
}
