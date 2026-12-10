use super::*;
use cortana_core::{Hook, JsonlTapeStore, TapeEntry, tool};

#[path = "task_retry_tests.rs"]
mod retries;

async fn wait_for_event(tape: &Tape, event: &str) -> Vec<TapeEntry> {
    time::timeout(TIMEOUT, async {
        loop {
            let entries = tape.entries().await.unwrap();
            if matches!(entries.last().map(|entry| &entry.kind),
                Some(EntryKind::Event { name, .. }) if name == event)
            {
                return entries;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

async fn assert_delivery(tape: &Tape, reply: Value) -> Vec<TapeEntry> {
    let entries = wait_for_event(tape, "task_delivered").await;
    assert_eq!(
        entries.last().unwrap().kind,
        EntryKind::Event {
            name: "task_delivered".into(),
            data: Value::Null,
        }
    );
    assert_eq!(
        entries[entries.len() - 2].kind,
        EntryKind::Event {
            name: "task_reply".into(),
            data: reply,
        }
    );
    entries
}

#[tokio::test]
async fn task_create_rejects_invalid_arguments() {
    let queue = Queue::new();
    let live = queue.live();
    for (args, expected) in [
        (json!({}), "missing field `prompt`"),
        (json!({"prompt":" "}), "nonempty"),
        (
            json!({"prompt":"a", "at":"2026-10-01 00:00", "delay_minutes":1}),
            "mutually exclusive",
        ),
        (json!({"prompt":"a", "delay_minutes":0}), "nonzero"),
        (json!({"prompt":"a", "every_minutes":0}), "nonzero"),
        (json!({"prompt":"a", "delay_minutes":-1}), "invalid value"),
        (json!({"prompt":"a", "every_minutes":1.5}), "invalid type"),
        (json!({"prompt":"a", "at":null}), "invalid type"),
        (
            json!({"prompt":"a", "at":"2026-02-30 00:00"}),
            "YYYY-MM-DD HH:MM",
        ),
        (
            json!({"prompt":"a", "at":"1969-12-31 00:00"}),
            "Current time is ",
        ),
        (
            json!({"prompt":"a", "delay_minutes":u64::MAX}),
            "out of range",
        ),
    ] {
        let error = invoke(&live, ORIGIN, "task_create", args.clone())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(expected), "{args} gave {error}");
        if expected == "Current time is " {
            assert!(error.contains("in the past") && error.contains("(UTC+08:00)"));
        }
    }
    assert!(!queue.path().exists());
}

#[tokio::test]
async fn task_create_calculates_next_run_for_each_schedule() {
    let queue = Queue::new();
    let live = queue.live();
    let at = offset().local(now() + 1440 * MINUTE_MS);
    let local_date = &at[..16];
    let stamp = offset().parse_local(local_date).unwrap();
    let mut results = Vec::new();
    for args in [
        json!({"prompt":"background"}),
        json!({"prompt":"delay", "delay_minutes":3}),
        json!({"prompt":"date", "at":local_date}),
        json!({"prompt":"repeat", "every_minutes":4}),
        json!({"prompt":"both", "delay_minutes":5, "every_minutes":2}),
        json!({"prompt":"date and repeat", "at":local_date, "every_minutes":7}),
    ] {
        results.push(create(&live, ORIGIN, args).await);
    }
    let file = queue.document();
    let tasks = file["tasks"].as_array().unwrap();
    let created = |index: usize| tasks[index]["created"].as_i64().unwrap();
    let expected = [
        created(0),
        created(1) + 3 * MINUTE_MS,
        stamp,
        created(3) + 4 * MINUTE_MS,
        created(4) + 5 * MINUTE_MS,
        stamp,
    ];
    let listing = list(&live).await;
    let schedules = [
        "background".into(),
        "after 3 minutes".into(),
        format!("at {at}"),
        "every 4 minutes".into(),
        "after 5 minutes, every 2 minutes".into(),
        format!("at {at}, every 7 minutes"),
    ];
    for (i, &next) in expected.iter().enumerate() {
        assert_eq!(tasks[i]["next"], next);
        assert_eq!(
            results[i],
            json!({"id":i+1, "next_run":offset().local(next)})
        );
        assert_eq!(
            listing[i],
            json!({"id":i+1, "origin":ORIGIN, "schedule":schedules[i],
            "next_run":offset().local(next), "running":false, "prompt":tasks[i]["prompt"]})
        );
    }
}

#[tokio::test]
async fn task_file_round_trips_and_allocates_ids_after_removal() {
    let queue = Queue::new();
    let live = queue.live();
    assert!(!queue.path().exists());
    assert_eq!(list(&live).await, json!([]));
    assert_eq!(
        create(&live, ORIGIN, json!({"prompt":"first"})).await["id"],
        1
    );
    let reopened = queue.live();
    assert_eq!(list(&live).await, list(&reopened).await);
    invoke(&reopened, ORIGIN, "task_cancel", json!({"id":1}))
        .await
        .unwrap();
    assert_eq!(list(&live).await, json!([]));
    assert_eq!(queue.document(), json!({"next_id":2, "tasks":[]}));
    let (a, b) = tokio::join!(
        create(&live, ORIGIN, json!({"prompt":"one writer"})),
        create(&reopened, ORIGIN, json!({"prompt":"another writer"})),
    );
    let mut ids = [a["id"].as_u64().unwrap(), b["id"].as_u64().unwrap()];
    ids.sort();
    assert_eq!(ids, [2, 3]);
    assert_eq!(queue.document()["next_id"], 4);
    assert_eq!(list(&queue.live()).await.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn due_tasks_handoff_deliver_success_and_failure_and_skip_empty_replies() {
    let queue = Queue::new();
    let live = queue.live();
    for prompt in ["success", "failure", "empty", "outbox failure"] {
        create(&live, ORIGIN, json!({"prompt":prompt})).await;
    }
    let script = Script(|request: LlmRequest| async move {
        assert_eq!(request.messages.len(), 1);
        assert!(request.system.contains("Current time is "));
        match task_prompt(&request) {
            "success" => say("Done"),
            "failure" => Err(format!("offline model failure\n{}", "detail".repeat(40)).into()),
            "empty" => say(" \n\t"),
            "outbox failure" => say("outbox failure"),
            prompt => panic!("unexpected prompt {prompt}"),
        }
    });
    let agent = agent(&live, Arc::default(), script);
    agent
        .tape("cortana:task:1")
        .append(
            EntryKind::Message(Message::User("old task context".into())),
            Value::Null,
        )
        .await
        .unwrap();
    let (_runner, mut replies) = Runner::start(&live, &agent);
    let mut delivered = [
        reply(&mut replies).await,
        reply(&mut replies).await,
        reply(&mut replies).await,
    ];
    delivered.sort();
    assert_eq!(
        delivered,
        [
            "[Task #1] Done",
            "[Task #2] failed: model call failed (offline model failure",
            "[Task #4] outbox failure"
        ]
    );
    wait_for_count(&queue, 1).await;
    let origin = agent.tape(ORIGIN).entries().await.unwrap();
    assert_eq!(origin.len(), 3);
    assert!(replies.try_recv().is_err());
    for (id, keyword, reply) in [
        (1, "success", json!(delivered[0])),
        (2, "failure", json!(delivered[1])),
        (3, "empty", Value::Null),
    ] {
        let entries = assert_delivery(&agent.tape(format!("cortana:task:{id}")), reply).await;
        let anchor = usize::from(id == 1);
        assert!(matches!(&entries[anchor].kind, EntryKind::Anchor { name, .. } if name == "task"));
        assert!(
            matches!(&entries[anchor+1].kind, EntryKind::Message(Message::User(prompt))
            if prompt.starts_with(&format!("[Scheduled task #{id}, created in {ORIGIN} at "))
                && prompt.contains("(UTC+08:00)") && prompt.ends_with(&format!("\n\n{keyword}")))
        );
    }
    let entries = wait_for_event(&agent.tape("cortana:task:4"), "task_delivery_failed").await;
    assert!(!entries.iter().any(|entry| matches!(
        &entry.kind, EntryKind::Event { name, .. } if name == "task_delivered"
    )));
}

#[tokio::test]
async fn overdue_recurring_task_runs_once_and_skips_missed_intervals_on_its_original_cadence() {
    let queue = Queue::new();
    let live = queue.live();
    create(
        &live,
        ORIGIN,
        json!({"prompt":"repeat me", "every_minutes":3}),
    )
    .await;
    let interval = 3 * MINUTE_MS;
    let original = now() - 4 * interval - 30_000;
    queue.set_next(original);
    let script = Script(|request: LlmRequest| async move {
        assert_eq!(request.messages.len(), 1);
        assert!(
            matches!(&request.messages[0], Message::User(prompt) if prompt.contains("repeats every 3 minutes"))
        );
        Err("offline recurring failure".into())
    });
    let agent = agent(&live, Arc::default(), script);
    let tape = agent.tape("cortana:task:1");
    tape.handoff("task", Value::Null).await.unwrap();
    tape.append(
        EntryKind::Message(Message::User("previous occurrence".into())),
        Value::Null,
    )
    .await
    .unwrap();
    tape.event("task_reply", Value::Null).await.unwrap();
    tape.event("task_delivered", Value::Null).await.unwrap();
    let (_runner, mut replies) = Runner::start(&live, &agent);
    let text = reply(&mut replies).await;
    assert!(text.contains("failed: model call failed (offline recurring failure)"));
    let entries = assert_delivery(&tape, json!(text)).await;
    assert!(matches!(&entries[4].kind, EntryKind::Anchor { name, .. } if name == "task"));
    let file = queue.document();
    assert_eq!(file["tasks"][0]["next"], original + 5 * interval);
    assert_eq!(file["tasks"].as_array().unwrap().len(), 1);
    assert!(replies.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn scheduler_polls_for_external_writes_and_preserves_other_origins() {
    let queue = Queue::new();
    let live = queue.live();
    create(&live, "elsewhere", json!({"prompt":"leave untouched"})).await;
    let before = queue.document()["tasks"][0].clone();
    let external = queue.live();
    let script = Script(|request: LlmRequest| async move {
        assert_eq!(task_prompt(&request), "external");
        say("Picked up")
    });
    let agent = agent(&live, Arc::default(), script);
    let (_runner, mut replies) = Runner::start(&live, &agent);
    time::sleep(Duration::from_secs(1)).await;
    assert!(replies.try_recv().is_err());
    assert!(
        agent
            .tape("cortana:task:1")
            .entries()
            .await
            .unwrap()
            .is_empty()
    );
    create(&external, ORIGIN, json!({"prompt":"external"})).await;
    let delivered = time::timeout(Duration::from_secs(60), replies.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(delivered, "[Task #2] Picked up");
    wait_for_count(&queue, 1).await;
    assert_eq!(queue.document()["tasks"][0], before);
}

#[tokio::test]
async fn nested_tasks_inherit_origin_and_a_task_can_cancel_itself() {
    let queue = Queue::new();
    let live = queue.live();
    create(&live, ORIGIN, json!({"prompt":"parent", "every_minutes":3})).await;
    queue.set_next(now() - 1000);
    let script = Script(|request: LlmRequest| async move {
        assert!(request.system.contains("(UTC+08:00)."));
        if task_prompt(&request) == "child" {
            assert!(matches!(&request.messages[0], Message::User(prompt)
                if prompt.starts_with("[Scheduled task #2, created in chat at ")));
            return say("Child reply");
        }
        if request.messages.len() == 1 {
            return Ok(LlmResponse {
                message: AssistantMessage {
                    tool_calls: vec![
                        tool_call("task_create", json!({"prompt":"child"})),
                        tool_call("task_cancel", json!({"id":1})),
                    ],
                    ..Default::default()
                },
                ..Default::default()
            });
        }
        assert!(
            matches!(&request.messages[2..], [Message::Tool(created), Message::Tool(cancelled)]
            if !created.is_error && !cancelled.is_error && cancelled.content == "Cancelled task #1.")
        );
        say("Parent reply")
    });
    let agent = agent(&live, Arc::default(), script);
    let (_runner, mut replies) = Runner::start(&live, &agent);
    let mut sent = [reply(&mut replies).await, reply(&mut replies).await];
    sent.sort();
    assert_eq!(sent, ["[Task #1] Parent reply", "[Task #2] Child reply"]);
    wait_for_count(&queue, 0).await;
}

#[tokio::test]
async fn due_tasks_run_concurrently_and_cancelling_a_running_task_aborts_it() {
    let queue = Queue::new();
    let live = queue.live();
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    let gates = (started.clone(), cancelled.clone());
    for prompt in ["hold", "quick"] {
        create(&live, ORIGIN, json!({"prompt":prompt})).await;
    }
    let script = Script(move |request: LlmRequest| {
        let (started, cancelled) = gates.clone();
        async move {
            if task_prompt(&request) == "hold" {
                let _cancelled = NotifyDrop(cancelled);
                started.notify_one();
                pending::<()>().await;
            }
            say("Quick reply")
        }
    });
    let agent = agent(&live, Arc::default(), script);
    let (_runner, mut replies) = Runner::start(&live, &agent);
    wait(started.notified()).await;
    assert_eq!(reply(&mut replies).await, "[Task #2] Quick reply");
    assert_eq!(list(&live).await[0]["running"], true);
    invoke(&live, ORIGIN, "task_cancel", json!({"id":1}))
        .await
        .unwrap();
    wait(cancelled.notified()).await;
    wait_for_count(&queue, 0).await;
    assert!(replies.try_recv().is_err());
    let turn = time::timeout(TIMEOUT, live.turn("cortana:task:1"))
        .await
        .unwrap();
    drop(turn);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_run_can_abort_a_task_that_already_removed_its_own_schedule() {
    let queue = Queue::new();
    let live = queue.live();
    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    let gates = (started.clone(), cancelled.clone());
    create(&live, ORIGIN, json!({"prompt":"cancel then hold"})).await;
    let script = Script(move |request: LlmRequest| {
        let (started, cancelled) = gates.clone();
        async move {
            if request.messages.len() == 1 {
                return Ok(LlmResponse {
                    message: AssistantMessage {
                        tool_calls: vec![tool_call("task_cancel", json!({"id": 1}))],
                        ..Default::default()
                    },
                    ..Default::default()
                });
            }
            assert!(matches!(&request.messages[2], Message::Tool(result) if !result.is_error));
            let _cancelled = NotifyDrop(cancelled);
            started.notify_one();
            pending().await
        }
    });
    let agent = agent(&live, Arc::default(), script);
    let (_runner, mut replies) = Runner::start(&live, &agent);
    wait(started.notified()).await;
    assert_eq!(list(&live).await, json!([]));
    invoke(&live, ORIGIN, "task_cancel", json!({"id":1}))
        .await
        .unwrap();
    wait(cancelled.notified()).await;
    assert!(replies.try_recv().is_err());
}

#[tokio::test]
async fn running_tasks_report_only_active_occurrences_in_id_order() {
    let queue = Queue::new();
    let live = queue.live();
    assert!(live.running_tasks().is_empty());
    create(&live, ORIGIN, json!({"prompt":"later", "delay_minutes":5})).await;
    assert!(live.running_tasks().is_empty());

    let topic = "chat~t2";
    invoke_on(
        &live,
        topic,
        Arc::new(serde_json::Map::from_iter([
            (crate::ORIGIN.into(), json!(ORIGIN)),
            (crate::THREAD.into(), json!(topic)),
        ])),
        "task_create",
        json!({"prompt":"Check reports"}),
    )
    .await
    .unwrap();
    create(&live, ORIGIN, json!({"prompt":"Review notes"})).await;
    let mut file = queue.document();
    file["tasks"][2].as_object_mut().unwrap().remove("thread");
    fs::write(queue.path(), file.to_string()).unwrap();

    let (started, mut starts) = mpsc::unbounded_channel();
    let finish = Arc::new(Notify::new());
    let script = Script({
        let finish = finish.clone();
        move |request: LlmRequest| {
            let (started, finish) = (started.clone(), finish.clone());
            async move {
                let prompt = task_prompt(&request);
                started.send(prompt.to_owned()).unwrap();
                match prompt {
                    "Check reports" => finish.notified().await,
                    "Review notes" => pending().await,
                    _ => panic!("Unexpected task prompt: {prompt}"),
                }
                say("Checked")
            }
        }
    });
    let agent = agent(&live, Arc::default(), script);
    let (runner, mut replies) = Runner::start(&live, &agent);
    let mut started = [reply(&mut starts).await, reply(&mut starts).await];
    started.sort();
    assert_eq!(started, ["Check reports", "Review notes"]);
    let expected = [
        RunningTaskSummary {
            id: 2,
            tape: "cortana:task:2".into(),
            origin: ORIGIN.into(),
            thread: Some(topic.into()),
            prompt: "Check reports".into(),
        },
        RunningTaskSummary {
            id: 3,
            tape: "cortana:task:3".into(),
            origin: ORIGIN.into(),
            thread: None,
            prompt: "Review notes".into(),
        },
    ];
    assert_eq!(live.running_tasks(), expected);
    assert_eq!(live.activity().1, 2);

    finish.notify_one();
    assert_eq!(reply(&mut replies).await, "[Task #2] Checked");
    wait(async {
        while live.is_task_running(2) {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(live.running_tasks().as_slice(), &expected[1..]);
    invoke(&live, ORIGIN, "task_cancel", json!({"id":3}))
        .await
        .unwrap();
    assert!(live.running_tasks().is_empty());
    assert_eq!(live.activity().1, 0);
    runner.stop().await;
}

#[tokio::test]
async fn an_interrupted_one_shot_resumes_on_restart_with_its_tool_history() {
    let queue = Queue::new();
    let live = queue.live();
    let tape_dir = queue.0.join("tapes");
    let started = Arc::new(Notify::new());
    let stopped = Arc::new(Notify::new());
    let gates = (started.clone(), stopped.clone());
    create(&live, ORIGIN, json!({"prompt":"restart"})).await;
    queue.set_next(now() - MINUTE_MS);
    let script = Script(|request: LlmRequest| async move {
        assert_eq!(task_prompt(&request), "restart");
        Ok(LlmResponse {
            message: AssistantMessage {
                content: "Already planned the work".into(),
                tool_calls: vec![tool_call(
                    "claude_code",
                    json!({"session":"offline-session"}),
                )],
                ..Default::default()
            },
            ..Default::default()
        })
    });
    let first = Arc::new(
        Agent::builder(Arc::new(script))
            .store(Arc::new(JsonlTapeStore::new(&tape_dir).unwrap()))
            .hook(Arc::new(TaskOrigin))
            .tool(tool(
                "claude_code",
                "Block the scripted Claude Code call",
                json!({"type":"object"}),
                move |_, _| {
                    let (started, stopped) = gates.clone();
                    async move {
                        let _stop = NotifyDrop(stopped);
                        started.notify_one();
                        pending().await
                    }
                },
            ))
            .build(),
    );
    let (runner, mut replies) = Runner::start(&live, &first);
    wait(started.notified()).await;
    runner.stop().await;
    wait(stopped.notified()).await;
    assert_eq!(queue.document()["tasks"].as_array().unwrap().len(), 1);
    assert!(replies.try_recv().is_err());

    let reopened = queue.live();
    let script = Script(|request: LlmRequest| async move {
        assert_eq!(task_prompt(&request), "restart");
        let [
            Message::User(_),
            Message::Assistant(earlier),
            Message::Tool(interrupted),
            Message::User(note),
        ] = request.messages.as_slice()
        else {
            panic!("expected the prior tool call and resume note");
        };
        assert_eq!(earlier.content, "Already planned the work");
        assert_eq!(
            earlier.tool_calls[0].arguments["session"],
            "offline-session"
        );
        assert_eq!(interrupted.call_id, earlier.tool_calls[0].id);
        assert!(interrupted.is_error);
        assert_eq!(
            interrupted.content,
            "tool call interrupted: no result recorded"
        );
        assert!(note.starts_with("[Cortana restarted at "));
        assert!(note.contains("(UTC+08:00) after this task (#1) was interrupted."));
        assert!(note.contains("check what they already did before repeating them"));
        say("Resumed")
    });
    let second = Arc::new(
        Agent::builder(Arc::new(script))
            .store(Arc::new(JsonlTapeStore::new(&tape_dir).unwrap()))
            .hook(Arc::new(TaskOrigin))
            .build(),
    );
    let (_runner, mut replies) = Runner::start(&reopened, &second);
    assert_eq!(reply(&mut replies).await, "[Task #1] Resumed");
    wait_for_count(&queue, 0).await;
    let tape = second.tape("cortana:task:1");
    let entries = assert_delivery(&tape, json!("[Task #1] Resumed")).await;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::Anchor { .. }))
            .count(),
        1
    );
    assert_eq!(second.tape(ORIGIN).entries().await.unwrap().len(), 1);
    assert!(replies.try_recv().is_err());
}

struct TaskOrigin;

#[async_trait]
impl Hook for TaskOrigin {
    async fn on_run_start(&self, run: &RunContext, _: &str) -> Result<(), BoxError> {
        assert_eq!(origin(run), ORIGIN);
        assert!(is_task(run));
        assert_eq!(task_id(run), Some(1));
        assert!(matches!(thread(run), ORIGIN | "chat~t2"));
        Ok(())
    }
}

#[tokio::test]
async fn an_interrupted_recurring_task_resumes_before_its_next_run() {
    let queue = Queue::new();
    let live = queue.live();
    create(
        &live,
        ORIGIN,
        json!({"prompt":"recurring work", "every_minutes":3}),
    )
    .await;
    let before = queue.document();
    assert!(before["tasks"][0]["next"].as_i64().unwrap() > now());
    let agent = agent(
        &live,
        Arc::default(),
        Script(|request: LlmRequest| async move {
            let [Message::User(note)] = request.messages.as_slice() else {
                panic!(
                    "expected the resume note for a task interrupted before recording its prompt"
                );
            };
            assert!(note.starts_with("[Cortana restarted at "));
            assert!(note.ends_with("\n\nrecurring work"));
            say("Recovered occurrence")
        }),
    );
    let tape = agent.tape("cortana:task:1");
    tape.handoff("task", Value::Null).await.unwrap();
    tape.event("run", json!({"status":"ok"})).await.unwrap();
    tape.handoff("task", Value::Null).await.unwrap();

    let (_runner, mut replies) = Runner::start(&live, &agent);
    let text = reply(&mut replies).await;
    assert_eq!(text, "[Task #1] Recovered occurrence");
    let entries = assert_delivery(&tape, json!(text)).await;
    assert_eq!(entries.len(), 8);
    assert_eq!(queue.document(), before);
}

fn no_model(live: &Live) -> Arc<Agent> {
    agent(
        live,
        Arc::default(),
        Script(|_: LlmRequest| async { panic!("unexpected model call") }),
    )
}

#[tokio::test]
async fn startup_delivers_pending_replies_without_running_the_model() {
    let queue = Queue::new();
    let live = queue.live();
    create(&live, ORIGIN, json!({"prompt":"one shot"})).await;
    let store = Arc::new(InMemoryTapeStore::default());
    let first = agent(
        &live,
        store.clone(),
        Script(|_: LlmRequest| async { say("Stored") }),
    );
    let turn = live.turn(ORIGIN).await;
    let (runner, mut replies) = Runner::start(&live, &first);
    let one_shot = first.tape("cortana:task:1");
    let before_delivery = wait_for_event(&one_shot, "task_reply").await;
    assert!(first.tape(ORIGIN).entries().await.unwrap().is_empty());
    assert!(replies.try_recv().is_err());
    runner.stop().await;
    drop(turn);

    let live = queue.live();
    create(&live, ORIGIN, json!({"prompt":"repeat", "every_minutes":3})).await;
    create(&live, ORIGIN, json!({"prompt":"empty reply"})).await;
    let repeating = queue.document()["tasks"][1].clone();
    let agent = agent(
        &live,
        store,
        Script(|_: LlmRequest| async { panic!("unexpected model call") }),
    );
    let pending = [(2, json!("[Task #2] Also stored")), (3, Value::Null)];
    for (id, text) in &pending {
        let tape = agent.tape(format!("cortana:task:{id}"));
        tape.handoff("task", Value::Null).await.unwrap();
        tape.event("run", json!({"status":"ok"})).await.unwrap();
        tape.event("task_reply", text.clone()).await.unwrap();
    }

    let (_runner, mut replies) = Runner::start(&live, &agent);
    let mut sent = [reply(&mut replies).await, reply(&mut replies).await];
    sent.sort();
    assert_eq!(sent, ["[Task #1] Stored", "[Task #2] Also stored"]);
    wait_for_count(&queue, 1).await;
    assert_eq!(
        assert_delivery(&one_shot, json!("[Task #1] Stored"))
            .await
            .len(),
        before_delivery.len() + 1
    );
    for (id, text) in pending {
        let tape = agent.tape(format!("cortana:task:{id}"));
        assert_eq!(assert_delivery(&tape, text).await.len(), 4);
    }
    assert_eq!(queue.document()["tasks"], json!([repeating]));
    assert_eq!(agent.tape(ORIGIN).entries().await.unwrap().len(), 2);
    assert!(replies.try_recv().is_err());
}

#[tokio::test]
async fn startup_cleans_up_finished_one_shots_and_preserves_the_legacy_recurrence() {
    let queue = Queue::new();
    let live = queue.live();
    create(&live, ORIGIN, json!({"prompt":"legacy one shot"})).await;
    create(
        &live,
        ORIGIN,
        json!({"prompt":"legacy repeat", "every_minutes":3}),
    )
    .await;
    create(&live, ORIGIN, json!({"prompt":"already delivered"})).await;
    let repeating = queue.document()["tasks"][1].clone();
    let agent = no_model(&live);
    for id in 1..=3 {
        let tape = agent.tape(format!("cortana:task:{id}"));
        tape.handoff("task", Value::Null).await.unwrap();
        tape.event("run", json!({"status":"error"})).await.unwrap();
        if id == 3 {
            tape.event("task_reply", json!("[Task #3] Done"))
                .await
                .unwrap();
            tape.event("task_delivered", Value::Null).await.unwrap();
        }
    }

    let (_runner, mut replies) = Runner::start(&live, &agent);
    wait_for_count(&queue, 1).await;
    assert_eq!(queue.document()["tasks"], json!([repeating]));
    for id in 1..=3 {
        let tape = agent.tape(format!("cortana:task:{id}"));
        assert_eq!(
            tape.entries().await.unwrap().len(),
            if id == 3 { 4 } else { 2 }
        );
    }
    assert!(agent.tape(ORIGIN).entries().await.unwrap().is_empty());
    assert!(replies.try_recv().is_err());
}

#[tokio::test]
async fn cancelling_a_task_after_multiple_restarts_aborts_it_and_removes_it() {
    let queue = Queue::new();
    let live = queue.live();
    create(
        &live,
        ORIGIN,
        json!({"prompt":"resume then hold", "every_minutes":3}),
    )
    .await;
    let started = Arc::new(Notify::new());
    let stopped = Arc::new(Notify::new());
    let gates = (started.clone(), stopped.clone());
    let script = move |request: LlmRequest| {
        let (started, stopped) = gates.clone();
        async move {
            assert!(matches!(request.messages.last(), Some(Message::User(note))
                if note.starts_with("[Cortana restarted at ")));
            let _stop = NotifyDrop(stopped);
            started.notify_one();
            pending().await
        }
    };
    let store = Arc::new(InMemoryTapeStore::default());
    let first = agent(&live, store.clone(), Script(script.clone()));
    let tape = first.tape("cortana:task:1");
    tape.handoff("task", Value::Null).await.unwrap();
    tape.append(
        EntryKind::Message(Message::User("earlier input".into())),
        Value::Null,
    )
    .await
    .unwrap();

    let (runner, mut replies) = Runner::start(&live, &first);
    wait(started.notified()).await;
    runner.stop().await;
    wait(stopped.notified()).await;
    assert!(replies.try_recv().is_err());

    let live = queue.live();
    let agent = agent(&live, store, Script(script));

    let (_runner, mut replies) = Runner::start(&live, &agent);
    wait(started.notified()).await;
    assert_eq!(list(&live).await[0]["running"], true);
    assert_eq!(
        invoke(&live, ORIGIN, "task_cancel", json!({"id":1}))
            .await
            .unwrap(),
        "Cancelled task #1."
    );
    wait(stopped.notified()).await;
    assert_eq!(list(&live).await, json!([]));
    assert_eq!(tape.entries().await.unwrap().len(), 4);
    assert!(replies.try_recv().is_err());
}

struct SwitchOutbox {
    accepted: AtomicBool,
    fail: AtomicBool,
    sent: mpsc::UnboundedSender<String>,
}

#[async_trait]
impl Outbox for SwitchOutbox {
    fn accepts(&self, tape: &str) -> bool {
        tape == ORIGIN && self.accepted.load(SeqCst)
    }

    async fn send(&self, tape: &str, _: &str, text: &str) -> Result<(), BoxError> {
        assert!(self.accepts(tape));
        self.sent.send(text.into()).unwrap();
        if self.fail.load(SeqCst) {
            return Err("offline delivery failure".into());
        }
        Ok(())
    }
}

fn outbox(accepted: bool, fail: bool) -> (Arc<SwitchOutbox>, mpsc::UnboundedReceiver<String>) {
    let (sent, receive) = mpsc::unbounded_channel();
    (
        Arc::new(SwitchOutbox {
            accepted: AtomicBool::new(accepted),
            fail: AtomicBool::new(fail),
            sent,
        }),
        receive,
    )
}

#[tokio::test]
async fn reconcile_preserves_and_resumes_released_once_and_recurring_tasks() {
    for repeat in [false, true] {
        let queue = Queue::new();
        let live = queue.live();
        let args = if repeat {
            json!({"prompt":"work", "every_minutes":30})
        } else {
            json!({"prompt":"work"})
        };
        create(&live, ORIGIN, args).await;
        queue.set_next(now() - 10_000);
        let started = Arc::new(Notify::new());
        let stopped = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let tools = (started.clone(), stopped.clone());
        let model_calls = calls.clone();
        let agent = Arc::new(
            Agent::builder(Arc::new(Script(move |request: LlmRequest| {
                let calls = model_calls.clone();
                async move {
                    if calls.fetch_add(1, SeqCst) == 0 {
                        assert_eq!(task_prompt(&request), "work");
                        return Ok(LlmResponse {
                            message: AssistantMessage {
                                tool_calls: vec![tool_call("wait", json!({}))],
                                ..Default::default()
                            },
                            ..Default::default()
                        });
                    }
                    assert!(matches!(request.messages.last(), Some(Message::User(note))
                    if note.contains("from where you stopped")));
                    say("Finished")
                }
            })))
            .tool(tool(
                "wait",
                "Wait for a route change",
                json!({}),
                move |_, _| {
                    let (started, stopped) = tools.clone();
                    async move {
                        let _stop = NotifyDrop(stopped);
                        started.notify_one();
                        pending().await
                    }
                },
            ))
            .build(),
        );
        let (outbox, mut sent) = outbox(false, false);
        let runner = Runner(tokio::spawn(
            live.clone().run(agent.clone(), outbox.clone()),
        ));
        outbox.accepted.store(true, SeqCst);
        live.reconcile().await;
        wait(started.notified()).await;
        let next = queue.document()["tasks"][0]["next"].as_i64().unwrap();
        if repeat {
            assert!(next > now() + 20 * MINUTE_MS);
        }
        outbox.accepted.store(false, SeqCst);
        live.reconcile().await;
        assert_eq!(live.activity().1, 0);
        wait(stopped.notified()).await;
        assert_eq!(queue.document()["tasks"].as_array().unwrap().len(), 1);
        assert!(sent.try_recv().is_err());

        outbox.accepted.store(true, SeqCst);
        live.reconcile().await;
        assert_eq!(reply(&mut sent).await, "[Task #1] Finished");
        let entries =
            assert_delivery(&agent.tape("cortana:task:1"), json!("[Task #1] Finished")).await;
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(entry.kind, EntryKind::Anchor { .. }))
                .count(),
            1
        );
        if repeat {
            assert_eq!(queue.document()["tasks"][0]["next"], next);
        } else {
            wait_for_count(&queue, 0).await;
        }
        live.reconcile().await;
        runner.stop().await;
        assert_eq!(calls.load(SeqCst), 2);
        assert!(sent.try_recv().is_err());
    }
}

#[tokio::test]
async fn failed_delivery_is_parked_until_reconcile_and_appended_to_origin_once() {
    let queue = Queue::new();
    let live = queue.live();
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    create(&live, ORIGIN, json!({"prompt":"work once"})).await;
    let agent = agent(
        &live,
        Arc::default(),
        Script(move |_: LlmRequest| {
            count.fetch_add(1, SeqCst);
            async { say("Saved result") }
        }),
    );
    let (outbox, mut sent) = outbox(true, true);
    let runner = Runner(tokio::spawn(
        live.clone().run(agent.clone(), outbox.clone()),
    ));
    let text = reply(&mut sent).await;
    let tape = agent.tape("cortana:task:1");
    let entries = wait_for_event(&tape, "task_delivery_failed").await;
    assert!(!entries.iter().any(|entry| matches!(&entry.kind,
        EntryKind::Event { name, .. } if name == "task_delivered")));
    let snapshots = live.tasks(&*outbox, &agent).await.unwrap();
    assert_eq!(snapshots.len(), 1);
    assert!(snapshots[0].pending_delivery);

    outbox.fail.store(false, SeqCst);
    create(&live, "elsewhere", json!({"prompt":"wake the scheduler"})).await;
    assert!(
        time::timeout(Duration::from_millis(70), sent.recv())
            .await
            .is_err()
    );
    assert_eq!(agent.tape(ORIGIN).entries().await.unwrap().len(), 1);
    live.reconcile().await;

    assert_eq!(reply(&mut sent).await, text);
    wait_for_event(&tape, "task_delivered").await;
    wait_for_count(&queue, 1).await;
    assert_eq!(calls.load(SeqCst), 1);
    assert_eq!(agent.tape(ORIGIN).entries().await.unwrap().len(), 1);
    assert!(sent.try_recv().is_err());
    runner.stop().await;
}

#[tokio::test]
async fn a_repeat_keeps_its_schedule_and_reconciles_earlier_failed_results() {
    let queue = Queue::new();
    let live = queue.live();
    create(
        &live,
        ORIGIN,
        json!({"prompt":"repeat", "every_minutes":30}),
    )
    .await;
    queue.set_next(now() - 1000);
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let agent = agent(
        &live,
        Arc::default(),
        Script(move |_: LlmRequest| {
            let index = count.fetch_add(1, SeqCst);
            async move { say(if index == 0 { "First" } else { "Second" }) }
        }),
    );
    let (outbox, mut sent) = outbox(true, true);
    let _runner = Runner(tokio::spawn(
        live.clone().run(agent.clone(), outbox.clone()),
    ));
    let tape = agent.tape("cortana:task:1");
    assert_eq!(reply(&mut sent).await, "[Task #1] First");
    wait_for_event(&tape, "task_delivery_failed").await;
    outbox.fail.store(false, SeqCst);

    queue.set_next(now() - 1000);
    create(&live, "elsewhere", json!({"prompt":"wake scheduler"})).await;
    assert_eq!(reply(&mut sent).await, "[Task #1] Second");
    wait_for_event(&tape, "task_delivered").await;
    assert!(
        live.tasks(&*outbox, &agent)
            .await
            .unwrap()
            .iter()
            .any(|task| task.id == 1 && task.pending_delivery)
    );

    live.reconcile().await;
    assert_eq!(reply(&mut sent).await, "[Task #1] First");
    time::timeout(TIMEOUT, async {
        while live
            .tasks(&*outbox, &agent)
            .await
            .unwrap()
            .iter()
            .any(|task| task.id == 1 && task.pending_delivery)
        {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(requests.load(SeqCst), 2);
    assert_eq!(agent.tape(ORIGIN).entries().await.unwrap().len(), 2);
}

#[tokio::test]
async fn a_durable_final_answer_is_delivered_after_stop_before_the_run_event() {
    let queue = Queue::new();
    let live = queue.live();
    create(&live, ORIGIN, json!({"prompt":"work once"})).await;
    let agent = no_model(&live);
    let tape = agent.tape("cortana:task:1");
    tape.append(
        EntryKind::Anchor {
            name: "task".into(),
            state: Value::Null,
        },
        json!({"scheduled_at":now()}),
    )
    .await
    .unwrap();
    tape.append(
        EntryKind::Message(Message::User("work once".into())),
        Value::Null,
    )
    .await
    .unwrap();
    tape.append(
        EntryKind::Message(Message::Assistant(AssistantMessage {
            content: "Result is durable".into(),
            ..Default::default()
        })),
        json!({"run_id":"fixture"}),
    )
    .await
    .unwrap();
    let (_runner, mut sent) = Runner::start(&live, &agent);
    assert_eq!(reply(&mut sent).await, "[Task #1] Result is durable");
    wait_for_count(&queue, 0).await;
}

#[tokio::test]
async fn tasks_without_a_thread_still_deliver_to_the_original_tape() {
    let queue = Queue::new();
    let live = queue.live();
    create(&live, ORIGIN, json!({"prompt":"legacy"})).await;
    let mut file = queue.document();
    file["tasks"][0].as_object_mut().unwrap().remove("thread");
    fs::write(queue.path(), file.to_string()).unwrap();

    let agent = Arc::new(
        Agent::builder(Arc::new(Script(|_: LlmRequest| async {
            say("legacy result")
        })))
        .hook(Arc::new(TaskOrigin))
        .build(),
    );
    let (_runner, mut replies) = Runner::start(&live, &agent);
    assert_eq!(reply(&mut replies).await, "[Task #1] legacy result");
    assert_eq!(agent.tape(ORIGIN).entries().await.unwrap().len(), 1);
}

#[tokio::test]
async fn delivery_to_topic_two_does_not_wait_for_topic_one() {
    let queue = Queue::new();
    let live = queue.live();
    let topic = "chat~t2";
    invoke_on(
        &live,
        topic,
        Arc::new(serde_json::Map::from_iter([
            (crate::ORIGIN.into(), json!(ORIGIN)),
            (crate::THREAD.into(), json!(topic)),
        ])),
        "task_create",
        json!({"prompt":"topic two"}),
    )
    .await
    .unwrap();
    assert_eq!(queue.document()["tasks"][0]["thread"], topic);
    let agent = Arc::new(
        Agent::builder(Arc::new(Script(|_: LlmRequest| async {
            say("topic result")
        })))
        .hook(Arc::new(TaskOrigin))
        .build(),
    );
    let _topic_one = live.turn(ORIGIN).await;
    let (_runner, mut replies) = Runner::start(&live, &agent);
    assert_eq!(reply(&mut replies).await, "[Task #1] topic result");
    assert!(agent.tape(ORIGIN).entries().await.unwrap().is_empty());
    assert_eq!(
        agent.tape(topic).entries().await.unwrap()[0].meta["task_id"],
        1
    );
}

struct DynamicOutbox {
    desktop_online: AtomicBool,
    telegram_online: AtomicBool,
    fail_telegram: AtomicBool,
    resolved: std::sync::Mutex<String>,
    sent: mpsc::UnboundedSender<(String, String, String)>,
}

#[async_trait]
impl Outbox for DynamicOutbox {
    fn accepts(&self, origin: &str) -> bool {
        match origin {
            "desktop" => self.desktop_online.load(SeqCst),
            "telegram:1001" => self.telegram_online.load(SeqCst),
            _ => false,
        }
    }

    async fn resolve_destination(&self, _origin: &str, _thread: &str, _created_at: i64) -> String {
        self.resolved.lock().unwrap().clone()
    }

    async fn send(&self, origin: &str, thread: &str, text: &str) -> Result<(), BoxError> {
        assert!(self.accepts(origin));
        if origin == "telegram:1001" && self.fail_telegram.load(SeqCst) {
            return Err("transient telegram error".into());
        }
        self.sent
            .send((origin.to_owned(), thread.to_owned(), text.to_owned()))
            .unwrap();
        Ok(())
    }
}

#[tokio::test]
async fn resolve_destination_follows_thread_and_parks_when_resolved_channel_is_offline() {
    let queue = Queue::new();
    let live = queue.live();
    let topic = "desktop~t1";
    invoke_on(
        &live,
        topic,
        Arc::new(serde_json::Map::from_iter([
            (crate::ORIGIN.into(), json!("desktop")),
            (crate::THREAD.into(), json!(topic)),
        ])),
        "task_create",
        json!({"prompt":"audit PR #42"}),
    )
    .await
    .unwrap();

    let (tx, mut rx) = mpsc::unbounded_channel();
    let outbox = Arc::new(DynamicOutbox {
        desktop_online: AtomicBool::new(true),
        telegram_online: AtomicBool::new(false),
        fail_telegram: AtomicBool::new(false),
        resolved: std::sync::Mutex::new("desktop".into()),
        sent: tx,
    });
    let outbox_in_model = outbox.clone();
    let agent = agent(
        &live,
        Arc::default(),
        Script(move |_: LlmRequest| {
            // While the task runs, the owner follows up on Telegram, which then goes offline.
            *outbox_in_model.resolved.lock().unwrap() = "telegram:1001".into();
            async { say("PR #42 audit complete") }
        }),
    );

    let runner = Runner(tokio::spawn(
        live.clone().run(agent.clone(), outbox.clone()),
    ));
    let task_tape = agent.tape("cortana:task:1");
    wait_for_event(&task_tape, "task_reply").await;

    // Must NOT fall back to desktop even though desktop is online.
    assert!(
        time::timeout(Duration::from_millis(80), rx.recv())
            .await
            .is_err(),
        "must not silently fall back to desktop when resolved target telegram is offline"
    );
    assert!(agent.tape(topic).entries().await.unwrap().is_empty());
    let snaps = live.tasks(&*outbox, &agent).await.unwrap();
    assert_eq!(snaps.len(), 1);
    assert!(snaps[0].pending_delivery);

    // Bring Telegram back online and reconcile -> delivers to Telegram with accurate channel meta.
    outbox.telegram_online.store(true, SeqCst);
    live.reconcile().await;
    let (channel, delivered_thread, text) =
        time::timeout(TIMEOUT, rx.recv()).await.unwrap().unwrap();
    assert_eq!(channel, "telegram:1001");
    assert_eq!(delivered_thread, topic);
    assert_eq!(text, "[Task #1] PR #42 audit complete");
    let entries = wait_for_event(&task_tape, "task_delivered").await;
    assert_eq!(entries.last().unwrap().meta["channel"], "telegram:1001");
    wait_for_count(&queue, 0).await;
    runner.stop().await;
}

#[tokio::test]
async fn failed_send_then_redirect_records_actual_delivered_channel() {
    let queue = Queue::new();
    let live = queue.live();
    let topic = "desktop~t2";
    invoke_on(
        &live,
        topic,
        Arc::new(serde_json::Map::from_iter([
            (crate::ORIGIN.into(), json!("telegram:1001")),
            (crate::THREAD.into(), json!(topic)),
        ])),
        "task_create",
        json!({"prompt":"deploy check"}),
    )
    .await
    .unwrap();

    let (tx, mut rx) = mpsc::unbounded_channel();
    let outbox = Arc::new(DynamicOutbox {
        desktop_online: AtomicBool::new(true),
        telegram_online: AtomicBool::new(true),
        fail_telegram: AtomicBool::new(true),
        resolved: std::sync::Mutex::new("telegram:1001".into()),
        sent: tx,
    });
    let agent = agent(
        &live,
        Arc::default(),
        Script(|_: LlmRequest| async { say("deploy green") }),
    );
    let runner = Runner(tokio::spawn(
        live.clone().run(agent.clone(), outbox.clone()),
    ));
    let task_tape = agent.tape("cortana:task:1");
    wait_for_event(&task_tape, "task_delivery_failed").await;
    assert!(rx.try_recv().is_err());

    // Owner later follows up on Desktop for this work -> reconcile delivers to Desktop once.
    *outbox.resolved.lock().unwrap() = "desktop".into();
    live.reconcile().await;
    let (channel, delivered_thread, text) =
        time::timeout(TIMEOUT, rx.recv()).await.unwrap().unwrap();
    assert_eq!(channel, "desktop");
    assert_eq!(delivered_thread, topic);
    assert_eq!(text, "[Task #1] deploy green");
    let entries = wait_for_event(&task_tape, "task_delivered").await;
    assert_eq!(entries.last().unwrap().meta["channel"], "desktop");
    assert_eq!(agent.tape(topic).entries().await.unwrap().len(), 1);
    wait_for_count(&queue, 0).await;
    runner.stop().await;
}
