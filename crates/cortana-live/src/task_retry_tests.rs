use super::*;
use cortana_core::{ModelError, ToolResult};
use tokio::sync::oneshot;

fn live_with_policy(queue: &Queue, retry: TaskRetryPolicy) -> Live {
    queue.open_with_retry(Duration::ZERO, Arc::new(SleepProbe::default()), retry)
}

fn fast_policy(max_retries: u32) -> TaskRetryPolicy {
    TaskRetryPolicy {
        max_retries,
        base_delay: Duration::from_millis(10),
        max_delay: Duration::from_millis(35),
    }
}

fn unavailable() -> Result<LlmResponse, BoxError> {
    Err(ModelError::http(503, "upstream unavailable\nextra details", true).into())
}

fn lookup() -> Result<LlmResponse, BoxError> {
    Ok(LlmResponse {
        message: AssistantMessage {
            tool_calls: vec![tool_call("lookup", json!({}))],
            ..Default::default()
        },
        ..Default::default()
    })
}

fn recorded_retries(entries: &[TapeEntry]) -> Vec<&Value> {
    entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Event { name, data } if name == "task_retry" => Some(data),
            _ => None,
        })
        .collect()
}

async fn wait_for_retry(queue: &Queue, live: &Live, attempts: u32) -> Value {
    time::timeout(TIMEOUT, async {
        loop {
            let file = queue.document();
            let retry = &file["tasks"][0]["retry"];
            if retry["attempts"] == attempts && !live.is_task_running(1) {
                break retry.clone();
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

#[test]
fn retry_policy_clamps_the_delay_and_handles_large_failure_counts() {
    let policy = TaskRetryPolicy::default();
    assert_eq!(policy.max_retries, 8);
    assert_eq!(policy.delay_for_failure(0), Duration::ZERO);
    for (attempt, seconds) in [(1, 30), (2, 60), (3, 120), (7, 1800), (u32::MAX, 1800)] {
        assert_eq!(
            policy.delay_for_failure(attempt),
            Duration::from_secs(seconds)
        );
    }
    let uncapped = TaskRetryPolicy {
        base_delay: Duration::from_nanos(1),
        max_delay: Duration::MAX,
        ..policy
    };
    assert_eq!(
        uncapped.delay_for_failure(41),
        Duration::from_nanos(1 << 40)
    );
    assert_eq!(uncapped.delay_for_failure(u32::MAX), Duration::MAX);
    assert_eq!(
        TaskRetryPolicy {
            max_delay: Duration::ZERO,
            ..policy
        }
        .delay_for_failure(9),
        policy.base_delay
    );
    assert_eq!(
        TaskRetryPolicy {
            base_delay: Duration::ZERO,
            ..policy
        }
        .delay_for_failure(u32::MAX),
        Duration::ZERO
    );
}

#[tokio::test]
async fn retries_the_failed_step_with_escalating_delays_and_keeps_completed_tool_results() {
    let queue = Queue::new();
    let live = live_with_policy(&queue, fast_policy(3));
    create(&live, ORIGIN, json!({"prompt":"check the stored result"})).await;
    let calls = AtomicUsize::new(0);
    let model = Script(move |request: LlmRequest| {
        let call = calls.fetch_add(1, SeqCst);
        async move {
            assert_eq!(task_prompt(&request), "check the stored result");
            if call == 0 {
                assert_eq!(request.messages.len(), 1);
                return lookup();
            }
            let [
                Message::User(_),
                Message::Assistant(assistant),
                Message::Tool(result),
            ] = request.messages.as_slice()
            else {
                panic!("expected the original prompt and saved tool step");
            };
            assert_eq!(assistant.tool_calls.len(), 1);
            assert_eq!(result.call_id, assistant.tool_calls[0].id);
            assert_eq!(result.content, "stored result");
            if call <= 3 {
                unavailable()
            } else {
                say("Done")
            }
        }
    });
    let tool_runs = Arc::new(AtomicUsize::new(0));
    let tool_counter = tool_runs.clone();
    let agent = Arc::new(
        Agent::builder(Arc::new(model))
            .tool(tool("lookup", "Check once", json!({}), move |_, _| {
                tool_counter.fetch_add(1, SeqCst);
                async { Ok("stored result".into()) }
            }))
            .build(),
    );
    let (_runner, mut replies) = Runner::start(&live, &agent);
    assert_eq!(reply(&mut replies).await, "[Task #1] Done");
    wait_for_count(&queue, 0).await;
    let entries = assert_delivery(&agent.tape(task_tape(1)), json!("[Task #1] Done")).await;
    assert_eq!(tool_runs.load(SeqCst), 1);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::Message(Message::User(_))))
            .count(),
        1
    );
    let retry_events = recorded_retries(&entries);
    assert_eq!(retry_events.len(), 3);
    for (index, delay) in [10, 20, 35].into_iter().enumerate() {
        let event = retry_events[index];
        let failed_at = event["failed_at"].as_i64().unwrap();
        assert_eq!(event["attempts"], index + 1);
        assert_eq!(event["status"], 503);
        assert_eq!(
            event["last_error"],
            "model call failed (upstream unavailable"
        );
        assert_eq!(event["next_retry"], failed_at + delay);
        if let Some(previous) = index.checked_sub(1) {
            assert!(failed_at >= retry_events[previous]["next_retry"].as_i64().unwrap());
        }
    }
    assert!(replies.try_recv().is_err());
}

#[tokio::test]
async fn resets_the_failure_count_after_new_progress() {
    let queue = Queue::new();
    let live = live_with_policy(&queue, fast_policy(2));
    create(&live, ORIGIN, json!({"prompt":"make progress"})).await;
    let calls = AtomicUsize::new(0);
    let model = Script(move |request: LlmRequest| {
        let call = calls.fetch_add(1, SeqCst);
        async move {
            assert_eq!(task_prompt(&request), "make progress");
            assert_eq!(request.messages.len(), if call < 3 { 1 } else { 3 });
            match call {
                0 | 1 | 3 => unavailable(),
                2 => lookup(),
                4 => say("Recovered with progress"),
                _ => panic!("unexpected model call"),
            }
        }
    });
    let agent = Arc::new(
        Agent::builder(Arc::new(model))
            .tool(tool("lookup", "Make progress", json!({}), |_, _| async {
                Ok("found it".into())
            }))
            .build(),
    );
    let (_runner, mut replies) = Runner::start(&live, &agent);
    let text = reply(&mut replies).await;
    assert_eq!(text, "[Task #1] Recovered with progress");
    let entries = assert_delivery(&agent.tape(task_tape(1)), json!(text)).await;
    let retries = recorded_retries(&entries);
    let failures: Vec<_> = retries
        .iter()
        .map(|event| event["attempts"].as_u64().unwrap())
        .collect();
    assert_eq!(failures, [1, 2, 1]);
    assert_eq!(
        retries[2]["next_retry"].as_i64().unwrap() - retries[2]["failed_at"].as_i64().unwrap(),
        10
    );
}

#[tokio::test]
async fn startup_resumes_immediately_from_disk_and_keeps_the_backoff_count() {
    let queue = Queue::new();
    let tape_dir = queue.0.join("tapes");
    let policy = TaskRetryPolicy {
        base_delay: Duration::from_secs(600),
        ..TaskRetryPolicy::default()
    };
    let live = live_with_policy(&queue, policy);
    create(&live, ORIGIN, json!({"prompt":"recover from disk"})).await;
    drop(live);

    for attempts in 1..=2 {
        let live = live_with_policy(&queue, policy);
        let agent = Arc::new(
            Agent::builder(Arc::new(Script(|request: LlmRequest| async move {
                assert_eq!(task_prompt(&request), "recover from disk");
                assert_eq!(request.messages.len(), 1);
                unavailable()
            })))
            .store(Arc::new(JsonlTapeStore::new(&tape_dir).unwrap()))
            .build(),
        );
        let (runner, mut replies) = Runner::start(&live, &agent);
        let retry = wait_for_retry(&queue, &live, attempts).await;
        assert!(retry["next_retry"].as_i64().unwrap() > now() + MINUTE_MS);
        assert_eq!(
            retry["next_retry"].as_i64().unwrap() - retry["failed_at"].as_i64().unwrap(),
            i64::from(attempts) * 600_000
        );
        let entries = agent.tape(task_tape(1)).entries().await.unwrap();
        let retries = recorded_retries(&entries);
        assert_eq!(retries.len(), attempts as usize);
        assert_eq!(retries.last(), Some(&&retry));
        assert!(replies.try_recv().is_err());
        runner.stop().await;
    }

    let live = live_with_policy(&queue, policy);
    let agent = Arc::new(
        Agent::builder(Arc::new(Script(|request: LlmRequest| async move {
            assert_eq!(task_prompt(&request), "recover from disk");
            assert_eq!(request.messages.len(), 1);
            say("Recovered after restarting")
        })))
        .store(Arc::new(JsonlTapeStore::new(&tape_dir).unwrap()))
        .build(),
    );
    let (_runner, mut replies) = Runner::start(&live, &agent);
    assert_eq!(
        reply(&mut replies).await,
        "[Task #1] Recovered after restarting"
    );
    wait_for_count(&queue, 0).await;
    assert_eq!(agent.tape(ORIGIN).entries().await.unwrap().len(), 1);
}

#[tokio::test]
async fn startup_recovers_the_retryable_run_event_when_the_queue_was_never_updated() {
    let queue = Queue::new();
    let live = queue.live();
    create(&live, ORIGIN, json!({"prompt":"use the prior result"})).await;
    let next = queue.document()["tasks"][0]["next"].as_i64().unwrap();
    let agent = agent(
        &live,
        Arc::default(),
        Script(|request: LlmRequest| async move {
            let [
                Message::User(prompt),
                Message::Assistant(_),
                Message::Tool(result),
            ] = request.messages.as_slice()
            else {
                panic!("expected saved progress after the crash")
            };
            assert_eq!(prompt, "the original task prompt");
            assert_eq!(result.content, "result recorded before failure");
            say("Resumed from the failure")
        }),
    );
    let tape = agent.tape(task_tape(1));
    tape.append(
        EntryKind::Anchor {
            name: "task".into(),
            state: Value::Null,
        },
        json!({"scheduled_at":next}),
    )
    .await
    .unwrap();
    let call = tool_call("lookup", json!({}));
    for message in [
        Message::User("the original task prompt".into()),
        Message::Assistant(AssistantMessage {
            tool_calls: vec![call.clone()],
            ..Default::default()
        }),
        Message::Tool(ToolResult {
            call_id: call.id,
            name: call.name,
            content: "result recorded before failure".into(),
            is_error: false,
            images: vec![],
        }),
    ] {
        tape.append(EntryKind::Message(message), Value::Null)
            .await
            .unwrap();
    }
    tape.event(
        "run",
        json!({
            "status":"error", "error":"model call failed (upstream unavailable)",
            "retryable":true, "status_code":503, "steps":2,
        }),
    )
    .await
    .unwrap();
    assert!(queue.document()["tasks"][0].get("retry").is_none());

    let (_runner, mut replies) = Runner::start(&live, &agent);
    assert_eq!(
        reply(&mut replies).await,
        "[Task #1] Resumed from the failure"
    );
    wait_for_count(&queue, 0).await;
}

#[tokio::test]
async fn uses_the_tape_retry_count_when_the_queue_write_did_not_happen() {
    let queue = Queue::new();
    let live = live_with_policy(&queue, fast_policy(3));
    create(&live, ORIGIN, json!({"prompt":"retry from tape"})).await;
    let next = queue.document()["tasks"][0]["next"].as_i64().unwrap();
    let agent = agent(
        &live,
        Arc::default(),
        Script(|request: LlmRequest| async move {
            assert_eq!(task_prompt(&request), "retry from tape");
            assert_eq!(request.messages.len(), 1);
            unavailable()
        }),
    );
    let tape = agent.tape(task_tape(1));
    tape.append(
        EntryKind::Anchor {
            name: "task".into(),
            state: Value::Null,
        },
        json!({"scheduled_at":next}),
    )
    .await
    .unwrap();
    tape.event(
        "run",
        json!({"status":"error","error":"upstream unavailable"}),
    )
    .await
    .unwrap();
    tape.event(
        "task_retry",
        json!({"attempts":3,"next_retry":next + 600_000}),
    )
    .await
    .unwrap();

    let (_runner, mut replies) = Runner::start(&live, &agent);
    assert_eq!(
        reply(&mut replies).await,
        "[Task #1] failed: model call failed (upstream unavailable"
    );
    wait_for_count(&queue, 0).await;
    assert_eq!(recorded_retries(&tape.entries().await.unwrap()).len(), 1);
}

#[tokio::test]
async fn exhaustion_clears_retry_state_and_delivers_failure_for_one_shots_and_recurring_tasks() {
    for recurring in [false, true] {
        let queue = Queue::new();
        let live = live_with_policy(&queue, fast_policy(2));
        let mut args = json!({"prompt":"always unavailable"});
        let scheduled = now() - 10_000;
        if recurring {
            args["every_minutes"] = json!(3);
        }
        create(&live, ORIGIN, args).await;
        queue.set_next(scheduled);
        let agent = agent(
            &live,
            Arc::default(),
            Script(|request: LlmRequest| async move {
                assert_eq!(request.messages.len(), 1);
                unavailable()
            }),
        );
        let (_runner, mut replies) = Runner::start(&live, &agent);
        let text = reply(&mut replies).await;
        assert_eq!(
            text,
            "[Task #1] failed: model call failed (upstream unavailable"
        );
        let entries = assert_delivery(&agent.tape(task_tape(1)), json!(text)).await;
        assert_eq!(recorded_retries(&entries).len(), 2);
        assert_eq!(
            entries
                .iter()
                .filter(
                    |entry| matches!(&entry.kind, EntryKind::Event { name, .. } if name == "run")
                )
                .count(),
            3
        );
        wait_for_count(&queue, usize::from(recurring)).await;
        if recurring {
            let file = queue.document();
            assert!(file["tasks"][0].get("retry").is_none());
            assert_eq!(file["tasks"][0]["next"], scheduled + 3 * MINUTE_MS);
        }
    }
}

#[tokio::test]
async fn permanent_model_failures_deliver_once_without_scheduling_a_retry() {
    let queue = Queue::new();
    let live = live_with_policy(&queue, fast_policy(2));
    create(&live, ORIGIN, json!({"prompt":"not authorized"})).await;
    let agent = agent(
        &live,
        Arc::default(),
        Script(|_: LlmRequest| async {
            Err(ModelError::http(401, "HTTP 401 Unauthorized", false).into())
        }),
    );
    let (_runner, mut replies) = Runner::start(&live, &agent);
    let text = reply(&mut replies).await;
    assert_eq!(
        text,
        "[Task #1] failed: model call failed (HTTP 401 Unauthorized)"
    );
    wait_for_count(&queue, 0).await;
    let entries = assert_delivery(&agent.tape(task_tape(1)), json!(text)).await;
    assert!(recorded_retries(&entries).is_empty());
}

#[tokio::test]
async fn reconcile_respects_a_retry_timer_and_the_waiting_task_can_be_cancelled() {
    let queue = Queue::new();
    let live = live_with_policy(
        &queue,
        TaskRetryPolicy {
            base_delay: Duration::from_secs(600),
            ..TaskRetryPolicy::default()
        },
    );
    create(&live, ORIGIN, json!({"prompt":"retry later"})).await;
    create(
        &live,
        ORIGIN,
        json!({"prompt":"future task","delay_minutes":1}),
    )
    .await;
    let calls = Arc::new(AtomicUsize::new(0));
    let requests = calls.clone();
    let agent = agent(
        &live,
        Arc::default(),
        Script(move |_: LlmRequest| {
            requests.fetch_add(1, SeqCst);
            async { unavailable() }
        }),
    );
    let (runner, mut replies) = Runner::start(&live, &agent);
    let saved = wait_for_retry(&queue, &live, 1).await;
    let (outbox, _) = outbox(true, false);
    let tasks = live.tasks(&*outbox, &agent).await.unwrap();
    assert_eq!(tasks.iter().map(|task| task.id).collect::<Vec<_>>(), [2, 1]);
    assert!(!tasks[1].running && !tasks[1].pending_delivery);
    let retry = tasks[1].retry.as_ref().unwrap();
    assert_eq!(retry.attempts, 1);
    assert_eq!(retry.max_attempts, 9);
    assert_eq!(retry.status, Some(503));
    assert_eq!(retry.next_retry, saved["next_retry"].as_i64().unwrap());
    let listing = list(&live).await;
    assert_eq!(listing[0]["retry"], json!(retry));
    assert_eq!(listing[0]["next_run"], offset().local(retry.next_retry));
    live.reconcile().await;
    time::sleep(Duration::from_millis(40)).await;
    assert_eq!(calls.load(SeqCst), 1);
    assert_eq!(queue.document()["tasks"][0]["retry"], saved);
    assert!(live.cancel_task(1, outbox).await.unwrap());
    assert_eq!(list(&live).await.as_array().unwrap().len(), 1);
    assert!(replies.try_recv().is_err());
    runner.stop().await;

    let reopened = queue.live();
    let (_runner, mut replies) = Runner::start(&reopened, &agent);
    reopened.reconcile().await;
    assert_eq!(calls.load(SeqCst), 1);
    assert_eq!(list(&reopened).await[0]["id"], 2);
    assert!(replies.try_recv().is_err());
}

#[tokio::test]
async fn a_repeating_task_finishes_its_failed_occurrence_on_the_original_schedule() {
    let queue = Queue::new();
    let live = live_with_policy(&queue, fast_policy(2));
    create(
        &live,
        ORIGIN,
        json!({"prompt":"periodic work","every_minutes":3}),
    )
    .await;
    let scheduled = now() - 10_000;
    queue.set_next(scheduled);
    let calls = AtomicUsize::new(0);
    let agent = agent(
        &live,
        Arc::default(),
        Script(move |request: LlmRequest| {
            let call = calls.fetch_add(1, SeqCst);
            async move {
                assert_eq!(task_prompt(&request), "periodic work");
                assert_eq!(request.messages.len(), 1);
                if call == 0 {
                    unavailable()
                } else {
                    say("Periodic work done")
                }
            }
        }),
    );
    let (_runner, mut replies) = Runner::start(&live, &agent);
    let text = reply(&mut replies).await;
    assert_eq!(text, "[Task #1] Periodic work done");
    let entries = assert_delivery(&agent.tape(task_tape(1)), json!(text)).await;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::Anchor { .. }))
            .count(),
        1
    );
    assert_eq!(entries[0].meta["scheduled_at"], scheduled);
    assert_eq!(recorded_retries(&entries).len(), 1);
    let file = queue.document();
    assert_eq!(file["tasks"][0]["next"], scheduled + 3 * MINUTE_MS);
    assert!(file["tasks"][0].get("retry").is_none());
}

#[tokio::test]
async fn mid_tool_crash_during_a_retry_resumes_as_interrupted_with_a_resume_note() {
    let queue = Queue::new();
    let live = live_with_policy(
        &queue,
        TaskRetryPolicy {
            base_delay: Duration::from_secs(600),
            ..TaskRetryPolicy::default()
        },
    );
    create(&live, ORIGIN, json!({"prompt":"finish the tool call"})).await;
    let next = queue.document()["tasks"][0]["next"].as_i64().unwrap();
    let mut file = queue.document();
    file["tasks"][0]["retry"] = json!({
        "attempts": 2,
        "next_retry": now() + 600_000,
        "last_error": "upstream unavailable",
        "status": 503,
        "failed_at": now(),
    });
    fs::write(queue.path(), file.to_string()).unwrap();

    let agent = agent(
        &live,
        Arc::default(),
        Script(|request: LlmRequest| async move {
            let Some(Message::User(note)) = request.messages.last() else {
                panic!("expected restart resume note after mid-tool crash");
            };
            assert!(
                note.contains("Tool calls that were cut off show as interrupted"),
                "unexpected note: {note}"
            );
            say("Recovered interrupted tool")
        }),
    );
    let tape = agent.tape(task_tape(1));
    tape.append(
        EntryKind::Anchor {
            name: "task".into(),
            state: Value::Null,
        },
        json!({"scheduled_at": next}),
    )
    .await
    .unwrap();
    tape.append(
        EntryKind::Message(Message::User("finish the tool call".into())),
        Value::Null,
    )
    .await
    .unwrap();
    tape.event(
        "run",
        json!({"status": "error", "error": "upstream unavailable", "retryable": true, "status_code": 503}),
    )
    .await
    .unwrap();
    tape.event(
        "task_retry",
        json!({"attempts": 2, "next_retry": now() + 600_000}),
    )
    .await
    .unwrap();
    tape.append(
        EntryKind::Message(Message::Assistant(AssistantMessage {
            tool_calls: vec![tool_call("lookup", json!({}))],
            ..Default::default()
        })),
        Value::Null,
    )
    .await
    .unwrap();

    let (outbox, _) = outbox(true, false);
    let snapshot = live.tasks(&*outbox, &agent).await.unwrap();
    assert!(snapshot[0].retry.is_none());

    let (_runner, mut replies) = Runner::start(&live, &agent);
    assert_eq!(
        reply(&mut replies).await,
        "[Task #1] Recovered interrupted tool"
    );
    wait_for_count(&queue, 0).await;
}

#[tokio::test]
async fn crash_between_retryable_run_event_and_task_retry_preserves_attempt_counts() {
    for (progressed, expected_attempts) in [(false, 3u64), (true, 2u64)] {
        let queue = Queue::new();
        let live = live_with_policy(
            &queue,
            TaskRetryPolicy {
                max_retries: 5,
                base_delay: Duration::from_secs(600),
                max_delay: Duration::from_secs(3600),
            },
        );
        create(&live, ORIGIN, json!({"prompt":"count failures"})).await;
        let next = queue.document()["tasks"][0]["next"].as_i64().unwrap();
        let mut file = queue.document();
        file["tasks"][0]["retry"] = json!({
            "attempts": 4,
            "next_retry": now() + 600_000,
            "last_error": "stale queue retry",
            "status": 503,
            "failed_at": now(),
        });
        fs::write(queue.path(), file.to_string()).unwrap();

        let agent = agent(
            &live,
            Arc::default(),
            Script(|_: LlmRequest| async { unavailable() }),
        );
        let tape = agent.tape(task_tape(1));
        tape.append(
            EntryKind::Anchor {
                name: "task".into(),
                state: Value::Null,
            },
            json!({"scheduled_at": next}),
        )
        .await
        .unwrap();
        tape.append(
            EntryKind::Message(Message::User("count failures".into())),
            Value::Null,
        )
        .await
        .unwrap();
        tape.event(
            "run",
            json!({"status": "error", "error": "upstream unavailable", "retryable": true, "status_code": 503}),
        )
        .await
        .unwrap();
        tape.event(
            "task_retry",
            json!({"attempts": 1, "next_retry": now() + 600_000}),
        )
        .await
        .unwrap();
        if progressed {
            let call = tool_call("lookup", json!({}));
            tape.append(
                EntryKind::Message(Message::Assistant(AssistantMessage {
                    tool_calls: vec![call.clone()],
                    ..Default::default()
                })),
                Value::Null,
            )
            .await
            .unwrap();
            tape.append(
                EntryKind::Message(Message::Tool(ToolResult {
                    call_id: call.id,
                    name: call.name,
                    content: "ok".into(),
                    is_error: false,
                    images: vec![],
                })),
                Value::Null,
            )
            .await
            .unwrap();
        }
        tape.event(
            "run",
            json!({"status": "error", "error": "upstream unavailable", "retryable": true, "status_code": 503}),
        )
        .await
        .unwrap();

        let (runner, mut replies) = Runner::start(&live, &agent);
        let retry = wait_for_retry(&queue, &live, expected_attempts as u32).await;
        assert_eq!(retry["attempts"], expected_attempts);
        assert!(replies.try_recv().is_err());
        runner.stop().await;
    }
}

#[tokio::test]
async fn undelivered_reply_with_stale_future_retry_delivers_on_startup() {
    let queue = Queue::new();
    let live = live_with_policy(
        &queue,
        TaskRetryPolicy {
            base_delay: Duration::from_secs(600),
            ..TaskRetryPolicy::default()
        },
    );
    create(&live, ORIGIN, json!({"prompt":"deliver reply"})).await;
    let next = queue.document()["tasks"][0]["next"].as_i64().unwrap();
    let mut file = queue.document();
    file["tasks"][0]["retry"] = json!({
        "attempts": 1,
        "next_retry": now() + 600_000,
        "last_error": "stale",
        "status": 503,
        "failed_at": now(),
    });
    fs::write(queue.path(), file.to_string()).unwrap();

    let agent = agent(
        &live,
        Arc::default(),
        Script(|_: LlmRequest| async { panic!("reply is already saved") }),
    );
    let tape = agent.tape(task_tape(1));
    tape.append(
        EntryKind::Anchor {
            name: "task".into(),
            state: Value::Null,
        },
        json!({"scheduled_at": next}),
    )
    .await
    .unwrap();
    tape.event("task_reply", json!("[Task #1] Already finished"))
        .await
        .unwrap();

    let (outbox, _) = outbox(true, false);
    let snapshot = live.tasks(&*outbox, &agent).await.unwrap();
    assert!(snapshot[0].pending_delivery);
    assert!(snapshot[0].retry.is_none());

    let (_runner, mut replies) = Runner::start(&live, &agent);
    assert_eq!(reply(&mut replies).await, "[Task #1] Already finished");
    wait_for_count(&queue, 0).await;
}

fn graceful(
    live: &Live,
    agent: &Arc<Agent>,
    outbox: Arc<dyn Outbox>,
) -> (oneshot::Sender<()>, JoinHandle<()>) {
    let (stop, stopped) = oneshot::channel();
    let worker = tokio::spawn(live.clone().run_until(agent.clone(), outbox, async {
        let _ = stopped.await;
    }));
    (stop, worker)
}

async fn shutdown(stop: oneshot::Sender<()>, worker: JoinHandle<()>) {
    stop.send(()).unwrap();
    time::timeout(TIMEOUT, worker).await.unwrap().unwrap();
}

async fn assert_paused(agent: &Agent, interrupted_tool: bool, attempts: u32) {
    let entries = agent.tape(task_tape(1)).entries().await.unwrap();
    assert_eq!(
        entries.last().unwrap().kind,
        EntryKind::Event {
            name: "task_paused".into(),
            data: json!({
                "reason": "shutdown",
                "interrupted_tool": interrupted_tool,
                "attempts": attempts,
            }),
        }
    );
}

#[tokio::test]
async fn graceful_shutdown_resumes_a_model_wait_without_a_new_prompt() {
    let queue = Queue::new();
    let live = queue.live();
    create(&live, ORIGIN, json!({"prompt":"wait for the model"})).await;
    let store = Arc::new(JsonlTapeStore::new(queue.0.join("tapes")).unwrap());
    let started = Arc::new(Notify::new());
    let signal = started.clone();
    let first = Arc::new(
        Agent::builder(Arc::new(Script(move |_: LlmRequest| {
            signal.notify_one();
            pending()
        })))
        .store(store.clone())
        .build(),
    );
    let (destination, _) = outbox(true, false);
    let (stop, worker) = graceful(&live, &first, destination);
    wait(started.notified()).await;
    shutdown(stop, worker).await;
    assert_paused(&first, false, 0).await;

    let restarted = queue.live();
    let resumed = Arc::new(
        Agent::builder(Arc::new(Script(|request: LlmRequest| async move {
            assert_eq!(request.messages.len(), 1);
            assert_eq!(task_prompt(&request), "wait for the model");
            say("Resumed")
        })))
        .store(store)
        .build(),
    );
    let (_runner, mut sent) = Runner::start(&restarted, &resumed);
    assert_eq!(reply(&mut sent).await, "[Task #1] Resumed");
    let entries = assert_delivery(&resumed.tape(task_tape(1)), json!("[Task #1] Resumed")).await;
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::Message(Message::User(_))))
            .count(),
        1
    );
}

#[tokio::test]
async fn graceful_shutdown_mid_tool_resumes_with_a_side_effect_check() {
    let queue = Queue::new();
    let live = queue.live();
    create(&live, ORIGIN, json!({"prompt":"look up the result"})).await;
    let store = Arc::new(InMemoryTapeStore::default());
    let started = Arc::new(Notify::new());
    let signal = started.clone();
    let first = Arc::new(
        Agent::builder(Arc::new(Script(|_: LlmRequest| async { lookup() })))
            .store(store.clone())
            .tool(tool(
                "lookup",
                "Wait after starting",
                json!({}),
                move |_, _| {
                    signal.notify_one();
                    pending()
                },
            ))
            .build(),
    );
    let (destination, _) = outbox(true, false);
    let (stop, worker) = graceful(&live, &first, destination);
    wait(started.notified()).await;
    shutdown(stop, worker).await;
    assert_paused(&first, true, 0).await;

    let restarted = queue.live();
    let second_started = Arc::new(Notify::new());
    let second_signal = second_started.clone();
    let waiting = agent(
        &restarted,
        store.clone(),
        Script(move |request: LlmRequest| {
            assert!(matches!(request.messages.last(), Some(Message::User(note))
                if note.contains("Tool calls that were cut off show as interrupted")));
            second_signal.notify_one();
            pending()
        }),
    );
    let (destination, _) = outbox(true, false);
    let (stop, worker) = graceful(&restarted, &waiting, destination);
    wait(second_started.notified()).await;
    shutdown(stop, worker).await;
    assert_paused(&waiting, false, 0).await;

    let third = queue.live();
    let resumed = agent(
        &third,
        store,
        Script(|request: LlmRequest| async move {
            let notes = request
                .messages
                .iter()
                .filter(|message| {
                    matches!(message, Message::User(note)
                    if note.contains("Tool calls that were cut off show as interrupted"))
                })
                .count();
            assert_eq!(notes, 1);
            assert!(request.messages.iter().any(|message| matches!(
                message, Message::Tool(result) if result.call_id == "lookup" && result.is_error
            )));
            say("Checked before continuing")
        }),
    );
    let (_runner, mut sent) = Runner::start(&third, &resumed);
    assert_eq!(
        reply(&mut sent).await,
        "[Task #1] Checked before continuing"
    );
}

#[tokio::test]
async fn pausing_a_retry_preserves_attempts_and_bypasses_the_old_timer() {
    let queue = Queue::new();
    let policy = TaskRetryPolicy {
        base_delay: Duration::from_secs(600),
        ..TaskRetryPolicy::default()
    };
    let live = live_with_policy(&queue, policy);
    create(&live, ORIGIN, json!({"prompt":"check the retry"})).await;
    let store = Arc::new(InMemoryTapeStore::default());
    let failing = agent(
        &live,
        store.clone(),
        Script(|_: LlmRequest| async { unavailable() }),
    );
    let (first, _sent) = Runner::start(&live, &failing);
    let retry = wait_for_retry(&queue, &live, 1).await;
    assert!(retry["next_retry"].as_i64().unwrap() > now() + MINUTE_MS);
    first.stop().await;

    for on_startup in [true, false] {
        let live = live_with_policy(&queue, policy);
        let started = Arc::new(Notify::new());
        let signal = started.clone();
        let waiting = agent(
            &live,
            store.clone(),
            Script(move |request: LlmRequest| {
                assert_eq!(request.messages.len(), 1);
                assert_eq!(task_prompt(&request), "check the retry");
                signal.notify_one();
                pending()
            }),
        );
        let (destination, _sent) = outbox(on_startup, false);
        let (stop, worker) = graceful(&live, &waiting, destination.clone());
        if !on_startup {
            tokio::task::yield_now().await;
            live.reconcile().await;
            assert!(!live.is_task_running(1));
            destination.accepted.store(true, SeqCst);
            live.reconcile().await;
        }
        wait(started.notified()).await;
        shutdown(stop, worker).await;
        assert_paused(&waiting, false, 1).await;
        assert_eq!(queue.document()["tasks"][0]["retry"], retry);
        assert!(
            live.tasks(&*destination, &waiting).await.unwrap()[0]
                .retry
                .is_none()
        );
    }

    let restarted = live_with_policy(&queue, policy);
    let failing = agent(
        &restarted,
        store,
        Script(|_: LlmRequest| async { unavailable() }),
    );
    let (_runner, _sent) = Runner::start(&restarted, &failing);
    wait_for_retry(&queue, &restarted, 2).await;
}

struct HoldRunEnd(Arc<Notify>);

#[async_trait]
impl Hook for HoldRunEnd {
    async fn on_run_end(
        &self,
        _: &RunContext,
        _: Result<&cortana_core::RunOutput, &cortana_core::Error>,
    ) -> Result<(), BoxError> {
        self.0.notify_one();
        pending().await
    }
}

#[tokio::test]
async fn graceful_shutdown_saves_an_already_recorded_final_reply() {
    let queue = Queue::new();
    let live = queue.live();
    create(&live, ORIGIN, json!({"prompt":"finish the work"})).await;
    let store = Arc::new(InMemoryTapeStore::default());
    let finished = Arc::new(Notify::new());
    let first = Arc::new(
        Agent::builder(Arc::new(Script(|_: LlmRequest| async {
            say("Already saved")
        })))
        .hook(Arc::new(HoldRunEnd(finished.clone())))
        .store(store.clone())
        .build(),
    );
    let (destination, mut sent) = outbox(true, false);
    let (stop, worker) = graceful(&live, &first, destination);
    wait(finished.notified()).await;
    shutdown(stop, worker).await;
    let tape = first.tape(task_tape(1));
    let entries = tape.entries().await.unwrap();
    assert_eq!(
        entries.last().unwrap().kind,
        EntryKind::Event {
            name: "task_reply".into(),
            data: json!("[Task #1] Already saved"),
        }
    );
    assert!(sent.try_recv().is_err());

    let restarted = queue.live();
    let resumed = agent(
        &restarted,
        store,
        Script(|_: LlmRequest| async { panic!("final reply should be delivered from tape") }),
    );
    let (_runner, mut sent) = Runner::start(&restarted, &resumed);
    assert_eq!(reply(&mut sent).await, "[Task #1] Already saved");
    wait_for_count(&queue, 0).await;
}

#[tokio::test]
async fn explicit_task_cancellation_drops_the_work_without_a_pause_checkpoint() {
    let queue = Queue::new();
    let live = queue.live();
    create(&live, ORIGIN, json!({"prompt":"cancel this work"})).await;
    let started = Arc::new(Notify::new());
    let signal = started.clone();
    let waiting = agent(
        &live,
        Arc::default(),
        Script(move |_: LlmRequest| {
            signal.notify_one();
            pending()
        }),
    );
    let (destination, mut sent) = outbox(true, false);
    let (stop, worker) = graceful(&live, &waiting, destination.clone());
    wait(started.notified()).await;
    assert!(live.cancel_task(1, destination).await.unwrap());
    shutdown(stop, worker).await;
    assert_eq!(queue.document()["tasks"], json!([]));
    let entries = waiting.tape(task_tape(1)).entries().await.unwrap();
    assert!(!entries.iter().any(|entry| matches!(&entry.kind,
        EntryKind::Event { name, .. } if name == "task_paused")));
    assert!(sent.try_recv().is_err());
}
