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
    Agent, AssistantMessage, BoxError, EntryKind, Message, RunContext, RunOptions, Tool, tool,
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
    running: Mutex<HashMap<u64, AbortHandle>>,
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
                    let runtime = live.clone();
                    live.0
                        .tasks
                        .edit(move |path, file| {
                            let mut cancelled = file.remove(id);
                            if cancelled {
                                file.write(path)?;
                            }
                            if abort {
                                let run = runtime.0.tasks.running.lock().unwrap().get(&id).cloned();
                                if let Some(run) = run {
                                    run.abort();
                                    cancelled = true;
                                }
                            }
                            if !cancelled {
                                return Err(format!("Task #{id} was not found").into());
                            }
                            Ok(format!("Cancelled task #{id}."))
                        })
                        .await
                }
            },
        ),
    ]
}

fn task_tape(id: u64) -> String {
    format!("cortana:task:{id}")
}

impl Live {
    pub(super) async fn run_tasks(&self, agent: Arc<Agent>, outbox: Arc<dyn Outbox>) {
        let mut workers = JoinSet::new();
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
                            continue;
                        }
                        let id = task.id;
                        let flight = Flight {
                            live: self.clone(),
                            id,
                        };
                        let (agent, outbox) = (agent.clone(), outbox.clone());
                        entry.insert(workers.spawn(async move {
                            let flight = flight;
                            if let Err(error) = flight.live.run_task(id, &agent, &outbox).await {
                                tracing::error!(id, %error, "Could not start scheduled task");
                                time::sleep(RECHECK).await;
                            }
                        }));
                    }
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
        id: u64,
        agent: &Agent,
        outbox: &Arc<dyn Outbox>,
    ) -> Result<(), BoxError> {
        let tape = agent.tape(task_tape(id));
        let (task, result) = {
            let _turn = self.0.activity.turn(tape.name(), false).await;
            let dest = outbox.clone();
            let task = self
                .0
                .tasks
                .edit(move |path, file| {
                    let now = now();
                    let Some(task) = file.tasks.iter_mut().find(|task| {
                        task.id == id && task.next <= now && dest.accepts(&task.origin)
                    }) else {
                        return Ok(None);
                    };
                    let occurrence = task.clone();
                    if let Some(minutes) = task.every_minutes {
                        let period = minutes_ms(minutes)?;
                        let elapsed = i128::from(now) - i128::from(task.next);
                        task.next = after(now, period - (elapsed % i128::from(period)) as i64)?;
                        file.write(path)?;
                    }
                    Ok(Some(occurrence))
                })
                .await?;
            let Some(task) = task else {
                return Ok(());
            };
            let result: Result<String, BoxError> = async {
                tape.handoff("task", Value::Null).await?;
                let state = Arc::new(Map::from_iter([(ORIGIN.to_owned(), json!(task.origin))]));
                let prompt = task.frame(self.0.clock.0);
                let options = RunOptions {
                    state,
                    ..Default::default()
                };
                Ok(agent.run(&tape, &prompt, options).await?.text)
            }
            .await;
            (task, result)
        };

        // Release the task tape before waiting for the origin or a pending manual sleep.
        let text = match result {
            Ok(text) if text.trim().is_empty() => None,
            Ok(text) => Some(format!("[Task #{id}] {text}")),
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
        };
        if let Some(content) = text {
            let _turn = self.0.activity.turn(&task.origin, false).await;
            let origin = agent.tape(task.origin.as_str());
            let message = Message::Assistant(AssistantMessage {
                content: content.clone(),
                ..Default::default()
            });
            match origin
                .append(EntryKind::Message(message), Value::Null)
                .await
            {
                Ok(_) => {
                    if let Err(error) = outbox.send(&task.origin, &content).await {
                        tracing::warn!(id, %error, "Scheduled task delivery failed");
                    }
                }
                Err(error) => tracing::error!(id, %error, "Could not record scheduled task reply"),
            }
        }
        if task.every_minutes.is_none() {
            // Retry a failed cleanup without repeating work or delivery in this process.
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
        Ok(())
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
