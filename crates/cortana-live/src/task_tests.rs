use super::*;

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
    wait_for_count(&queue, 0).await;
    let origin = agent.tape(ORIGIN).entries().await.unwrap();
    assert_eq!(origin.len(), 3);
    assert!(replies.try_recv().is_err());
    for (id, keyword) in [
        (1, "success"),
        (2, "failure"),
        (3, "empty"),
        (4, "outbox failure"),
    ] {
        let entries = agent
            .tape(format!("cortana:task:{id}"))
            .entries()
            .await
            .unwrap();
        let anchor = usize::from(id == 1);
        assert!(matches!(&entries[anchor].kind, EntryKind::Anchor { name, .. } if name == "task"));
        assert!(
            matches!(&entries[anchor+1].kind, EntryKind::Message(Message::User(prompt))
            if prompt.starts_with(&format!("[Scheduled task #{id}, created in {ORIGIN} at "))
                && prompt.contains("(UTC+08:00)") && prompt.ends_with(&format!("\n\n{keyword}")))
        );
    }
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
        assert!(
            matches!(&request.messages[0], Message::User(prompt) if prompt.contains("repeats every 3 minutes"))
        );
        Err("offline recurring failure".into())
    });
    let agent = agent(&live, Arc::default(), script);
    let (_runner, mut replies) = Runner::start(&live, &agent);
    assert!(
        reply(&mut replies)
            .await
            .contains("failed: model call failed (offline recurring failure)")
    );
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
async fn an_interrupted_one_shot_runs_on_restart_with_a_fresh_context() {
    let queue = Queue::new();
    let live = queue.live();
    let started = Arc::new(Notify::new());
    let stopped = Arc::new(Notify::new());
    let gates = (started.clone(), stopped.clone());
    create(&live, ORIGIN, json!({"prompt":"restart"})).await;
    queue.set_next(now() - MINUTE_MS);
    let script = Script(move |_: LlmRequest| {
        let (started, stopped) = gates.clone();
        async move {
            let _stop = NotifyDrop(stopped);
            started.notify_one();
            pending::<Result<LlmResponse, BoxError>>().await
        }
    });
    let store = Arc::new(InMemoryTapeStore::default());
    let first = agent(&live, store.clone(), script);
    let (runner, mut replies) = Runner::start(&live, &first);
    wait(started.notified()).await;
    runner.stop().await;
    wait(stopped.notified()).await;
    assert_eq!(queue.document()["tasks"].as_array().unwrap().len(), 1);
    assert!(replies.try_recv().is_err());

    let reopened = queue.live();
    let second = agent(
        &reopened,
        store,
        Script(|request: LlmRequest| async move {
            assert_eq!(request.messages.len(), 1);
            assert_eq!(task_prompt(&request), "restart");
            say("Restarted")
        }),
    );
    let (_runner, mut replies) = Runner::start(&reopened, &second);
    assert_eq!(reply(&mut replies).await, "[Task #1] Restarted");
    wait_for_count(&queue, 0).await;
    let tape = second.tape("cortana:task:1").entries().await.unwrap();
    assert_eq!(
        tape.iter()
            .filter(|entry| matches!(entry.kind, EntryKind::Anchor { .. }))
            .count(),
        2
    );
}
