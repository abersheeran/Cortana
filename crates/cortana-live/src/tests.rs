use std::{
    fs,
    future::{Future, pending},
    path::PathBuf,
    pin::Pin,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};

use cortana_core::{
    AssistantMessage, Delta, EntryKind, InMemoryTapeStore, LlmRequest, LlmResponse, Message, Model,
    RunContext, Tape, ToolCall, ToolContext,
};
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
    time,
};

use super::*;
use crate::clock::{MINUTE_MS, now};

#[path = "activity_tests.rs"]
mod activity;
#[path = "task_tests.rs"]
mod task;

const ORIGIN: &str = "chat";
const IDLE: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(5);

struct Queue(PathBuf);

impl Queue {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        Self(std::env::temp_dir().join(format!(
            "cortana-live-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, SeqCst),
        )))
    }

    fn path(&self) -> PathBuf {
        self.0.join("tasks.json")
    }

    fn open(&self, idle: Duration, sleeper: Arc<dyn Sleeper>) -> Live {
        self.open_with_retry(idle, sleeper, TaskRetryPolicy::default())
    }

    fn open_with_retry(
        &self,
        idle: Duration,
        sleeper: Arc<dyn Sleeper>,
        retry: TaskRetryPolicy,
    ) -> Live {
        Live::open(
            LiveConfig {
                tasks_path: self.path(),
                offset: offset(),
                idle,
                retry,
            },
            sleeper,
        )
        .unwrap()
    }

    fn live(&self) -> Live {
        self.open(Duration::ZERO, Arc::new(SleepProbe::default()))
    }

    fn document(&self) -> Value {
        serde_json::from_slice(&fs::read(self.path()).unwrap()).unwrap()
    }

    fn set_next(&self, stamp: i64) {
        let mut file = self.document();
        file["tasks"][0]["next"] = json!(stamp);
        fs::write(self.path(), file.to_string()).unwrap();
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn offset() -> UtcOffset {
    "+08:00".parse().unwrap()
}

async fn invoke(live: &Live, origin: &str, name: &str, args: Value) -> Result<String, BoxError> {
    invoke_on(live, origin, Arc::default(), name, args).await
}

async fn invoke_on(
    live: &Live,
    tape: &str,
    state: Arc<serde_json::Map<String, Value>>,
    name: &str,
    args: Value,
) -> Result<String, BoxError> {
    let tape = Tape::new(tape, Arc::new(InMemoryTapeStore::default()));
    let run = RunContext {
        run_id: "test".into(),
        tape,
        state,
        step: 1,
    };
    let call = tool_call(name, args.clone());
    let tool = live
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == name)
        .unwrap();
    tool.call(&ToolContext { run, call }, args).await
}

async fn create(live: &Live, origin: &str, args: Value) -> Value {
    serde_json::from_str(&invoke(live, origin, "task_create", args).await.unwrap()).unwrap()
}

async fn list(live: &Live) -> Value {
    serde_json::from_str(&invoke(live, ORIGIN, "task_list", json!({})).await.unwrap()).unwrap()
}

struct Script<F>(F);

#[async_trait]
impl<F, Fut> Model for Script<F>
where
    F: Fn(LlmRequest) -> Fut + Send + Sync,
    Fut: Future<Output = Result<LlmResponse, BoxError>> + Send,
{
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        (self.0)(request.clone()).await
    }
}

fn agent(live: &Live, store: Arc<InMemoryTapeStore>, model: impl Model + 'static) -> Arc<Agent> {
    let mut builder = Agent::builder(Arc::new(model))
        .store(store)
        .hook(live.hook());
    for tool in live.tools() {
        builder = builder.tool(tool);
    }
    Arc::new(builder.build())
}

fn say(text: &str) -> Result<LlmResponse, BoxError> {
    Ok(LlmResponse {
        message: AssistantMessage {
            content: text.into(),
            ..Default::default()
        },
        ..Default::default()
    })
}

fn tool_call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: name.into(),
        name: name.into(),
        arguments,
    }
}

fn task_prompt(request: &LlmRequest) -> &str {
    let Some(Message::User(prompt)) = request.messages.first() else {
        panic!("Missing task prompt");
    };
    prompt.split_once("\n\n").unwrap().1
}

struct Recorder {
    agent: Arc<Agent>,
    sent: mpsc::UnboundedSender<String>,
}

#[async_trait]
impl Outbox for Recorder {
    fn accepts(&self, tape: &str) -> bool {
        tape == ORIGIN
    }

    async fn send(&self, origin: &str, thread: &str, text: &str) -> Result<(), BoxError> {
        assert!(self.accepts(origin));
        let entries = self.agent.tape(thread).entries().await?;
        assert!(matches!(&entries.last().unwrap().kind,
            EntryKind::Message(Message::Assistant(message)) if message.content == text));
        self.sent.send(text.into()).unwrap();
        if text.ends_with("outbox failure") {
            return Err("offline outbox failure".into());
        }
        Ok(())
    }
}

struct Runner(JoinHandle<()>);

impl Runner {
    fn start(live: &Live, agent: &Arc<Agent>) -> (Self, mpsc::UnboundedReceiver<String>) {
        let (sent, replies) = mpsc::unbounded_channel();
        let recorder = Arc::new(Recorder {
            agent: agent.clone(),
            sent,
        });
        let worker = tokio::spawn(live.clone().run(agent.clone(), recorder));
        (Self(worker), replies)
    }

    async fn stop(mut self) {
        self.0.abort();
        assert!((&mut self.0).await.unwrap_err().is_cancelled());
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct SleepProbe {
    attempts: AtomicUsize,
    active: AtomicBool,
    started: Notify,
    stopped: Notify,
    release: Notify,
    fail: bool,
}

#[async_trait]
impl Sleeper for SleepProbe {
    async fn sleep(&self) -> Result<String, BoxError> {
        assert!(!self.active.swap(true, SeqCst), "sleep passes overlapped");
        let _guard = SleepPass(self);
        self.attempts.fetch_add(1, SeqCst);
        self.started.notify_one();
        self.release.notified().await;
        if self.fail {
            Err("offline sleep failure".into())
        } else {
            Ok("Dreamed".into())
        }
    }
}

struct SleepPass<'a>(&'a SleepProbe);

impl Drop for SleepPass<'_> {
    fn drop(&mut self) {
        self.0.active.store(false, SeqCst);
        self.0.stopped.notify_one();
    }
}

struct NotifyDrop(Arc<Notify>);

impl Drop for NotifyDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

async fn reply(replies: &mut mpsc::UnboundedReceiver<String>) -> String {
    time::timeout(TIMEOUT, replies.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn wait(future: impl Future<Output = ()>) {
    time::timeout(TIMEOUT, future).await.unwrap();
}

async fn assert_pending(future: Pin<&mut impl Future>) {
    tokio::select! {
        biased;
        _ = future => panic!("work finished before its gate was released"),
        _ = std::future::ready(()) => (),
    }
}

async fn wait_for_count(queue: &Queue, count: usize) {
    wait(async {
        while queue.document()["tasks"].as_array().unwrap().len() != count {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

#[test]
fn local_time_round_trips_offsets_and_date_rollovers() {
    for (offset, stamp, local) in [
        ("+00:00", 0, "1970-01-01 00:00"),
        ("+08:00", 16 * 60 * MINUTE_MS, "1970-01-02 00:00"),
        ("-05:30", 0, "1969-12-31 18:30"),
        ("+14:00", -14 * 60 * MINUTE_MS, "1970-01-01 00:00"),
        ("-14:00", 14 * 60 * MINUTE_MS, "1970-01-01 00:00"),
        ("+00:00", 951_782_400_000, "2000-02-29 00:00"),
        ("+00:00", 4_107_542_400_000, "2100-03-01 00:00"),
    ] {
        let zone: UtcOffset = offset.parse().unwrap();
        assert_eq!(zone.parse_local(local), Some(stamp), "{local}");
        assert_eq!(zone.local(stamp), format!("{local} (UTC{offset})"));
    }
    assert_eq!(
        UtcOffset::default().local(-1),
        "1969-12-31 23:59 (UTC+00:00)"
    );
}

#[test]
fn local_time_rejects_invalid_dates_and_formats() {
    for local in [
        "2026-02-30 00:00",
        "2100-02-29 00:00",
        "2026-04-31 00:00",
        "2026-01-00 00:00",
        "2026-00-01 00:00",
        "2026-01-01 24:00",
        "2026-01-01 23:60",
        "2026-1-01 08:00",
        "2026-01-01T08:00",
        "2026-01-01 08:00:00",
        "2026-01-01 08:00Z",
        "2026-01-01 0é:0",
    ] {
        assert!(offset().parse_local(local).is_none(), "{local}");
    }
    for offset in [
        "UTC", "+8:00", "08:00", "+14:01", "-15:00", "+00:60", "+０:00",
    ] {
        assert!(offset.parse::<UtcOffset>().is_err(), "{offset}");
    }
}
