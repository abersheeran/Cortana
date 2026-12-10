use super::*;

fn unused_agent(live: &Live) -> Arc<Agent> {
    agent(
        live,
        Arc::default(),
        Script(|_: LlmRequest| async { panic!("unexpected model call") }),
    )
}

#[tokio::test]
async fn turns_serialize_the_same_tape_and_allow_other_tapes() {
    let queue = Queue::new();
    let live = queue.live();
    let first = live.turn("one").await;
    let same = live.turn("one");
    tokio::pin!(same);
    assert_pending(same.as_mut()).await;

    let other = time::timeout(TIMEOUT, live.turn("two")).await.unwrap();
    assert_pending(same.as_mut()).await;
    drop(first);
    let second = time::timeout(TIMEOUT, same).await.unwrap();
    drop((second, other));
}

#[tokio::test(start_paused = true)]
async fn automatic_sleep_waits_for_idle_and_a_failure_is_not_repeated_without_activity() {
    let queue = Queue::new();
    let sleeper = Arc::new(SleepProbe {
        fail: true,
        ..Default::default()
    });
    let live = queue.open(IDLE, sleeper.clone());
    let agent = unused_agent(&live);
    let (_runner, _replies) = Runner::start(&live, &agent);
    let turn = live.turn(ORIGIN).await;
    time::sleep(IDLE * 2).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 0);
    drop(turn);

    time::sleep(IDLE - Duration::from_secs(1)).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 0);
    time::sleep(Duration::from_secs(1)).await;
    wait(sleeper.started.notified()).await;
    sleeper.release.notify_one();
    wait(sleeper.stopped.notified()).await;
    time::sleep(IDLE * 3).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 1);

    drop(live.turn(ORIGIN).await);
    time::sleep(IDLE).await;
    wait(sleeper.started.notified()).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn a_new_turn_drops_automatic_sleep_and_it_retries_at_the_next_idle() {
    let queue = Queue::new();
    let sleeper = Arc::new(SleepProbe::default());
    let live = queue.open(IDLE, sleeper.clone());
    let agent = unused_agent(&live);
    let (_runner, _replies) = Runner::start(&live, &agent);
    time::sleep(IDLE).await;
    wait(sleeper.started.notified()).await;
    assert!(sleeper.active.load(SeqCst));

    let turn = time::timeout(TIMEOUT, live.turn(ORIGIN)).await.unwrap();
    assert!(!sleeper.active.load(SeqCst));
    time::sleep(IDLE * 2).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 1);
    drop(turn);
    time::sleep(IDLE - Duration::from_secs(1)).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 1);
    time::sleep(Duration::from_secs(1)).await;
    wait(sleeper.started.notified()).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn a_due_task_drops_automatic_sleep_before_running() {
    let queue = Queue::new();
    let sleeper = Arc::new(SleepProbe::default());
    let live = queue.open(IDLE, sleeper.clone());
    let observed = sleeper.clone();
    let script = Script(move |_: LlmRequest| {
        let sleeper = observed.clone();
        async move {
            assert!(!sleeper.active.load(SeqCst));
            say("Awake")
        }
    });
    let agent = agent(&live, Arc::default(), script);
    let (_runner, mut replies) = Runner::start(&live, &agent);
    time::sleep(IDLE).await;
    wait(sleeper.started.notified()).await;
    create(&live, ORIGIN, json!({"prompt":"wake up"})).await;
    assert_eq!(reply(&mut replies).await, "[Task #1] Awake");
    wait_for_count(&queue, 0).await;
    // The owner is still idle, so the interrupted sleep resumes after the task.
    wait(sleeper.started.notified()).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 2);
}

#[tokio::test(start_paused = true)]
async fn task_runs_keep_cortana_awake_without_counting_as_activity() {
    const RUN: Duration = Duration::from_secs(2);
    let queue = Queue::new();
    let sleeper = Arc::new(SleepProbe::default());
    let live = queue.open(IDLE, sleeper.clone());
    let script = Script(|_: LlmRequest| async {
        time::sleep(RUN).await;
        say("Done")
    });
    let agent = agent(&live, Arc::default(), script);
    let (_runner, mut replies) = Runner::start(&live, &agent);
    drop(live.turn(ORIGIN).await);
    let conversation_end = time::Instant::now();

    create(&live, ORIGIN, json!({"prompt":"first"})).await;
    assert_eq!(reply(&mut replies).await, "[Task #1] Done");
    time::sleep(IDLE - RUN - Duration::from_secs(1)).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 0);
    wait(sleeper.started.notified()).await;
    // Idle counts from the conversation, not from the task that ended later.
    assert!(conversation_end.elapsed() < IDLE + RUN);
    sleeper.release.notify_one();
    wait(sleeper.stopped.notified()).await;

    create(&live, ORIGIN, json!({"prompt":"second"})).await;
    assert_eq!(reply(&mut replies).await, "[Task #2] Done");
    time::sleep(IDLE * 3).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn zero_idle_disables_automatic_sleep() {
    let queue = Queue::new();
    let sleeper = Arc::new(SleepProbe::default());
    let live = queue.open(Duration::ZERO, sleeper.clone());
    let agent = unused_agent(&live);
    let (_runner, _replies) = Runner::start(&live, &agent);
    drop(live.turn(ORIGIN).await);
    time::sleep(Duration::from_secs(600)).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn manual_sleep_waits_for_a_turn_blocks_new_turns_and_counts_as_an_attempt() {
    let queue = Queue::new();
    let sleeper = Arc::new(SleepProbe::default());
    let live = queue.open(IDLE, sleeper.clone());
    let agent = unused_agent(&live);
    let (_runner, _replies) = Runner::start(&live, &agent);
    let active = live.turn("old").await;
    let manual = live.sleep();
    tokio::pin!(manual);
    assert_pending(manual.as_mut()).await;
    assert!(!sleeper.active.load(SeqCst));

    let new_turn = live.turn("new");
    tokio::pin!(new_turn);
    assert_pending(new_turn.as_mut()).await;
    drop(active);
    assert_pending(manual.as_mut()).await;
    assert!(sleeper.active.load(SeqCst));
    assert_pending(new_turn.as_mut()).await;
    sleeper.release.notify_one();
    assert_eq!(manual.await.unwrap(), "Dreamed");
    let new_turn = time::timeout(TIMEOUT, new_turn).await.unwrap();
    assert!(!sleeper.active.load(SeqCst));
    drop(new_turn);

    sleeper.release.notify_one();
    assert_eq!(live.sleep().await.unwrap(), "Dreamed");
    time::sleep(IDLE * 2).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 2);
}

#[tokio::test]
async fn manual_sleep_between_task_run_and_delivery_does_not_deadlock() {
    let queue = Queue::new();
    let sleeper = Arc::new(SleepProbe::default());
    let live = queue.open(Duration::ZERO, sleeper.clone());
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let gates = (started.clone(), release.clone());
    create(
        &live,
        ORIGIN,
        json!({"prompt":"hold until manual sleep is waiting"}),
    )
    .await;
    let script = Script(move |_: LlmRequest| {
        let (started, release) = gates.clone();
        async move {
            started.notify_one();
            release.notified().await;
            say("Delivered")
        }
    });
    let agent = agent(&live, Arc::default(), script);
    let (_runner, mut replies) = Runner::start(&live, &agent);
    wait(started.notified()).await;

    let manual = live.sleep();
    tokio::pin!(manual);
    assert_pending(manual.as_mut()).await;
    assert!(!sleeper.active.load(SeqCst));
    release.notify_one();
    wait(async {
        tokio::select! {
            result = &mut manual => panic!("Manual sleep finished before it was released: {result:?}"),
            _ = sleeper.started.notified() => (),
        }
    }).await;
    assert!(replies.try_recv().is_err());
    assert!(agent.tape(ORIGIN).entries().await.unwrap().is_empty());
    sleeper.release.notify_one();
    assert_eq!(manual.await.unwrap(), "Dreamed");
    assert_eq!(reply(&mut replies).await, "[Task #1] Delivered");
    wait_for_count(&queue, 0).await;
}

#[tokio::test(start_paused = true)]
async fn external_observations_arm_one_idle_timer_without_postponing_or_waking_sleep() {
    let queue = Queue::new();
    let sleeper = Arc::new(SleepProbe::default());
    let live = queue.open(IDLE, sleeper.clone());
    let agent = unused_agent(&live);
    let (_runner, _replies) = Runner::start(&live, &agent);
    let second = Duration::from_secs(1);

    time::sleep(IDLE - second).await;
    live.arm_sleep_if_idle();
    time::sleep(second).await;
    wait(sleeper.started.notified()).await;
    live.arm_sleep_if_idle();
    assert!(sleeper.active.load(SeqCst));
    sleeper.release.notify_one();
    wait(sleeper.stopped.notified()).await;
    time::sleep(IDLE * 2).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 1);

    live.arm_sleep_if_idle();
    time::sleep(IDLE - second).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 1);
    live.arm_sleep_if_idle();
    time::sleep(second).await;
    wait(sleeper.started.notified()).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 2);
    sleeper.release.notify_one();
    wait(sleeper.stopped.notified()).await;

    let manual = tokio::spawn({
        let live = live.clone();
        async move { live.sleep().await }
    });
    wait(sleeper.started.notified()).await;
    live.arm_sleep_if_idle();
    assert!(sleeper.active.load(SeqCst));
    sleeper.release.notify_one();
    manual.await.unwrap().unwrap();
    time::sleep(IDLE * 2).await;
    assert_eq!(sleeper.attempts.load(SeqCst), 3);
}
