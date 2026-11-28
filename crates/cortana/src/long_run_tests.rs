use cortana_live::Outbox;
use cortana_topic::RouteHint;
use tokio::sync::{mpsc, oneshot};

use crate::{
    CLI_TAPE,
    desktop::{DESKTOP_TAPE, Desktop},
    hub::{Submission, Surface},
};

use super::*;

struct WorkingModel {
    steps: Vec<AssistantMessage>,
    requests: Mutex<Vec<LlmRequest>>,
    transcripts: Mutex<Vec<String>>,
    pause_first: bool,
    started: Notify,
    release: Notify,
}

impl WorkingModel {
    fn new(steps: impl IntoIterator<Item = AssistantMessage>, pause_first: bool) -> Arc<Self> {
        Arc::new(Self {
            steps: steps.into_iter().collect(),
            requests: Mutex::default(),
            transcripts: Mutex::default(),
            pause_first,
            started: Notify::new(),
            release: Notify::new(),
        })
    }
}

#[async_trait]
impl Model for WorkingModel {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let message = if request.system.starts_with("Write a checkpoint") {
            let [Message::User(transcript)] = request.messages.as_slice() else {
                panic!("expected a checkpoint transcript");
            };
            assert!(request.disable_tool_calls);
            assert!(request.tools.is_empty());
            self.transcripts.lock().unwrap().push(transcript.clone());
            answer(
                &json!({
                    "goal_update": null,
                    "pinned_add": {"directives": [], "facts": []},
                    "pinned_supersede": [], "pinned_retire": [],
                    "progress": {
                        "completed": [], "ruled_out": [], "open_questions": [],
                        "next_step": "Checkpoint for the remaining work"
                    }
                })
                .to_string(),
            )
        } else {
            let step = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(request.clone());
                requests.len() - 1
            };
            if step == 0 && self.pause_first {
                self.started.notify_one();
                self.release.notified().await;
            }
            self.steps.get(step).expect("unexpected extra step").clone()
        };
        Ok(LlmResponse {
            message,
            ..Default::default()
        })
    }
}

fn work(name: &str, arguments: Value) -> AssistantMessage {
    AssistantMessage {
        tool_calls: vec![call(name, arguments)],
        ..Default::default()
    }
}

fn answer(text: &str) -> AssistantMessage {
    AssistantMessage {
        content: text.into(),
        ..Default::default()
    }
}

fn judge() -> Arc<Script> {
    Arc::new(Script {
        reply: Some(Ok("Research")),
        ..Default::default()
    })
}

async fn desktop_turn(app: &Arc<App>, id: &str, input: &str, hint: RouteHint) {
    app.hub
        .submit(
            app,
            DESKTOP_TAPE,
            Submission::new(id.into(), input.into(), hint),
        )
        .await
        .unwrap();
}

async fn desktop_reply(frames: &mut mpsc::UnboundedReceiver<Option<Value>>, id: &str) -> Value {
    time::timeout(Duration::from_secs(5), async {
        loop {
            let frame = frames.recv().await.unwrap().unwrap();
            if frame["event"] == "turn_finished" && frame["turn"] == id {
                assert!(frame["error"].is_null(), "{frame}");
                break frame["text"].clone();
            }
        }
    })
    .await
    .expect("desktop turn did not finish")
}

#[tokio::test]
async fn desktop_conversation_finishes_126_steps_with_default_settings() {
    let dir = Temp::new();
    let model = WorkingModel::new(
        (1..=125)
            .map(|step| work("memory_search", json!({"query":format!("memory {step}")})))
            .chain([answer("All checks completed")]),
        false,
    );
    let store = Arc::new(InMemoryTapeStore::default());
    let app = Arc::new(dir.app(model.clone(), judge(), store.clone()));
    let (desktop, mut frames) = Desktop::channel();
    app.hub.attach(DESKTOP_TAPE, Surface::Desktop(desktop));

    desktop_turn(&app, "work", "Check all memories", RouteHint::New).await;
    assert_eq!(
        desktop_reply(&mut frames, "work").await,
        "All checks completed"
    );
    app.hub.wait_idle(DESKTOP_TAPE).await;
    let topic = app
        .topics
        .list(DESKTOP_TAPE, true)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let entries = store.read(&topic.tape).await.unwrap();
    assert!(entries.iter().any(|entry| matches!(
        &entry.kind, EntryKind::Event { name, data } if
            name == "run" && data["status"] == "ok" && data["steps"] == 126
    )));
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(
                &entry.kind, EntryKind::Message(Message::Tool(result)) if !result.is_error
            ))
            .count(),
        125
    );
    assert!(
        model
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| !request.disable_tool_calls)
    );
}

#[tokio::test]
async fn same_topic_interjection_is_read_after_the_in_run_checkpoint() {
    let dir = Temp::new();
    let model = WorkingModel::new(
        [
            work(
                "memory_search",
                json!({"query": "large result ".repeat(40)}),
            ),
            answer("I used the new deadline"),
        ],
        true,
    );
    let store = Arc::new(InMemoryTapeStore::default());
    let app = Arc::new(dir.app_with_context_tokens(model.clone(), judge(), store.clone(), 80));
    let (desktop, mut frames) = Desktop::channel();
    app.hub.attach(DESKTOP_TAPE, Surface::Desktop(desktop));

    desktop_turn(&app, "original", "Check the notes", RouteHint::New).await;
    time::timeout(Duration::from_secs(5), model.started.notified())
        .await
        .unwrap();
    let topic = app
        .topics
        .list(DESKTOP_TAPE, true)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let owner_update = "Use Friday as the deadline";
    desktop_turn(&app, "update", owner_update, RouteHint::Topic(topic.id)).await;
    model.release.notify_one();

    assert_eq!(
        desktop_reply(&mut frames, "original").await,
        "I used the new deadline"
    );
    app.hub.wait_idle(DESKTOP_TAPE).await;
    let entries = store.read(&topic.tape).await.unwrap();
    let anchor = entries
        .iter()
        .find(|entry| {
            matches!(&entry.kind,
        EntryKind::Anchor { name, .. } if name == "compact")
        })
        .unwrap();
    let update = entries
        .iter()
        .find(|entry| entry.meta["message_id"] == "update")
        .unwrap();
    assert!(anchor.id < update.id);
    assert!(anchor.meta["run_id"].is_string());
    assert_eq!(anchor.meta["run_id"], update.meta["run_id"]);
    let transcripts = model.transcripts.lock().unwrap();
    assert_eq!(transcripts.len(), 1);
    assert!(transcripts[0].contains("Owner: Check the notes"));
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(matches!(&requests[1].messages[..],
        [Message::User(checkpoint), Message::User(message)]
        if checkpoint.starts_with("[handoff: compact |")
            && message == &format!("{INTERJECTION_FRAME}{owner_update}")
    ));
}

struct TaskOutbox(mpsc::UnboundedSender<String>);

#[async_trait]
impl Outbox for TaskOutbox {
    fn accepts(&self, origin: &str) -> bool {
        origin == CLI_TAPE
    }

    async fn send(&self, origin: &str, thread: &str, text: &str) -> Result<(), BoxError> {
        assert_eq!((origin, thread), (CLI_TAPE, CLI_TAPE));
        self.0.send(text.into())?;
        Ok(())
    }
}

#[tokio::test]
async fn background_task_compacts_its_own_tape_and_delivers_the_result() {
    let dir = Temp::new();
    let model = WorkingModel::new(
        [
            work(
                "task_create",
                json!({"prompt":"Check the background records"}),
            ),
            answer("Task started"),
            work(
                "memory_search",
                json!({"query":"large task records ".repeat(50)}),
            ),
            answer("Background records checked"),
        ],
        false,
    );
    let store = Arc::new(InMemoryTapeStore::default());
    let judge = judge();
    let app = dir.app_with_context_tokens(model.clone(), judge.clone(), store.clone(), 160);
    assert_eq!(
        app.respond(CLI_TAPE, "Start a background task", None, None)
            .await
            .unwrap(),
        "Task started"
    );

    let (send, mut replies) = mpsc::unbounded_channel();
    let (stop, shutdown) = oneshot::channel();
    let outbox = Arc::new(TaskOutbox(send));
    let runner = tokio::spawn(app.live.clone().run_until(
        app.agent.clone(),
        outbox.clone(),
        async {
            let _ = shutdown.await;
        },
    ));
    let reply = time::timeout(Duration::from_secs(5), async {
        let reply = replies.recv().await.unwrap();
        // A one-shot task is removed only after its result has been delivered.
        while !app
            .live
            .tasks(outbox.as_ref(), &app.agent)
            .await
            .unwrap()
            .is_empty()
        {
            time::sleep(Duration::from_millis(5)).await;
        }
        reply
    })
    .await;
    stop.send(()).unwrap();
    runner.await.unwrap();
    assert_eq!(reply.unwrap(), "[Task #1] Background records checked");

    let entries = store.read("cortana:task:1").await.unwrap();
    assert!(matches!(&entries[0].kind, EntryKind::Anchor { name, .. } if name == "task"));
    let checkpoint = entries
        .iter()
        .find(|entry| {
            matches!(&entry.kind,
        EntryKind::Anchor { name, .. } if name == "compact")
        })
        .unwrap();
    assert!(checkpoint.meta["run_id"].is_string());
    assert!(judge.requests.lock().unwrap().is_empty());
    let transcripts = model.transcripts.lock().unwrap();
    assert_eq!(transcripts.len(), 1);
    assert!(transcripts[0].contains("Check the background records"));
    let requests = model.requests.lock().unwrap();
    assert!(matches!(&requests[3].messages[..], [Message::User(text)]
        if text.starts_with("[handoff: compact |") && text.contains("Resume this run")));
}

#[tokio::test]
async fn manual_dreaming_compacts_and_preserves_progress_when_stuck() {
    let dir = Temp::new();
    let steps = std::iter::once(answer("Noted your request"))
        .chain((0..8).map(|_| work("memory", json!({"command":"list", "path":""}))));
    let model = WorkingModel::new(steps, false);
    let store = Arc::new(InMemoryTapeStore::default());
    let app = dir.app_with_context_tokens(model.clone(), judge(), store.clone(), 100);
    app.respond(CLI_TAPE, "Remember the work so far", None, None)
        .await
        .unwrap();
    let short_term = dir.0.join("SHORT-TERM.md");
    let note = "Short-term notes to verify. ".repeat(60);
    fs::write(&short_term, &note).unwrap();
    let before = fs::read(dir.0.join(".state.json")).unwrap();

    let error = app
        .respond(CLI_TAPE, "/dream", None, None)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("memory consolidation stopped after repeated tool steps")
    );
    assert_eq!(fs::read_to_string(short_term).unwrap(), note);
    assert_eq!(fs::read(dir.0.join(".state.json")).unwrap(), before);
    assert!(!model.transcripts.lock().unwrap().is_empty());
}
