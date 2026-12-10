use super::*;

fn turn(hub: &Hub, name: &str, id: u64, caption: &str, text: &str) -> QueuedTurn {
    let topic = TopicInfo {
        id,
        tape: format!("{name}~t{id}"),
        title: format!("Queued topic {id}"),
        ..default_topic(name)
    };
    QueuedTurn {
        id: format!("turn-{id}"),
        channel: name.into(),
        conv: hub.conversation(name),
        text: text.into(),
        caption: caption.into(),
        display_text: None,
        display_attachments: None,
        attachments: Vec::new(),
        topic,
        tg_message_id: None,
        original_tg_message_id: None,
        reply_to: None,
        trigger_seq: 0,
        arrival_reply_epoch: 0,
        surface: Surface::Terminal,
        command: false,
        internal_approval: None,
        resume_mode: None,
        interjected_emitted: AtomicBool::new(false),
    }
}

fn approval(hub: &Hub, name: &str, id: u64) -> Arc<QueuedTurn> {
    Arc::new(QueuedTurn {
        internal_approval: Some(Map::new()),
        ..turn(hub, name, id, "", "Internal approval details")
    })
}

fn command(hub: &Hub, name: &str, id: u64) -> Arc<QueuedTurn> {
    Arc::new(QueuedTurn {
        command: true,
        ..turn(hub, name, id, "/dream", "/dream")
    })
}

fn running(trigger: Arc<QueuedTurn>) -> RunningTurn {
    let active_channel = trigger.channel.clone();
    let active_turn_id = trigger.id.clone();
    let active_surface = trigger.surface.clone();
    RunningTurn {
        trigger,
        start_entry_id: 0,
        active_channel,
        active_turn_id,
        active_surface,
        title: "Refreshed title".into(),
        pending: VecDeque::new(),
        absorbed: Vec::new(),
        max_absorbed_seq: 0,
        reply_epoch: 0,
        abort_handle: tokio::spawn(async {}).abort_handle(),
        cancel_notify: watch::channel(()).1,
        accepting: true,
        cancelled: false,
    }
}

#[tokio::test]
async fn active_work_skips_commands_and_stopped_turns_and_keeps_queued_work() {
    let hub = Hub::default();
    let telegram = "telegram:42";
    hub.space(telegram).topics.lock().unwrap().insert(
        1,
        TopicSlot {
            inbox: [
                command(&hub, telegram, 1),
                approval(&hub, telegram, 1),
                Arc::new(turn(&hub, telegram, 1, "", "Later owner request")),
            ]
            .into(),
            ..Default::default()
        },
    );
    let name = "desktop";
    let desktop = hub.space(name);
    desktop.topics.lock().unwrap().extend([
        (
            4,
            TopicSlot {
                inbox: [command(&hub, name, 4)].into(),
                ..Default::default()
            },
        ),
        (
            3,
            TopicSlot {
                running: Some(RunningTurn {
                    cancelled: true,
                    ..running(Arc::new(turn(&hub, name, 3, "", "Stopped request")))
                }),
                inbox: [Arc::new(turn(&hub, name, 3, " ", "Queued after stop"))].into(),
                ..Default::default()
            },
        ),
        (
            2,
            TopicSlot {
                running: Some(running(command(&hub, name, 2))),
                inbox: [
                    command(&hub, name, 2),
                    Arc::new(turn(
                        &hub,
                        name,
                        2,
                        "Caption after command",
                        "Attachment text",
                    )),
                ]
                .into(),
                ..Default::default()
            },
        ),
        (
            1,
            TopicSlot {
                running: Some(RunningTurn {
                    cancelled: true,
                    ..running(Arc::new(turn(&hub, name, 1, "", "Stopped request")))
                }),
                ..Default::default()
            },
        ),
    ]);

    assert_eq!(
        hub.active_work(),
        [
            ActiveConversationWork {
                conversation: name.into(),
                topic_id: 2,
                tape: "desktop~t2".into(),
                title: "Queued topic 2".into(),
                status: "queued",
                request: "Caption after command".into(),
            },
            ActiveConversationWork {
                conversation: name.into(),
                topic_id: 3,
                tape: "desktop~t3".into(),
                title: "Queued topic 3".into(),
                status: "queued",
                request: "Queued after stop".into(),
            },
            ActiveConversationWork {
                conversation: telegram.into(),
                topic_id: 1,
                tape: "telegram:42~t1".into(),
                title: "Queued topic 1".into(),
                status: "queued",
                request: String::new(),
            },
        ]
    );
}

#[tokio::test]
async fn active_work_uses_refreshed_titles_and_only_owner_messages() {
    let hub = Hub::default();
    let name = "desktop";
    let space = hub.space(name);
    let internal = approval(&hub, name, 2);
    let mut active = running(internal.clone());
    active.absorbed.push(internal.clone());
    active.pending.push_back(internal.clone());
    space.topics.lock().unwrap().insert(
        2,
        TopicSlot {
            running: Some(active),
            ..Default::default()
        },
    );
    assert_eq!(
        hub.active_work(),
        [ActiveConversationWork {
            conversation: name.into(),
            topic_id: 2,
            tape: "desktop~t2".into(),
            title: "Refreshed title".into(),
            status: "running",
            request: String::new(),
        }]
    );

    let update = |update: &dyn Fn(&mut RunningTurn)| {
        let mut topics = space.topics.lock().unwrap();
        let active = topics.get_mut(&2).unwrap().running.as_mut().unwrap();
        update(active);
    };
    update(&|active| {
        active.absorbed.extend([
            Arc::new(turn(&hub, "desktop", 2, "", "Older owner input")),
            Arc::new(turn(
                &hub,
                "desktop",
                2,
                "Absorbed caption",
                "Attachment text",
            )),
            approval(&hub, "desktop", 2),
        ]);
    });
    assert_eq!(hub.active_work()[0].request, "Absorbed caption");
    update(&|active| {
        active.pending.extend([
            Arc::new(turn(&hub, "desktop", 2, "\t ", "Pending owner text")),
            approval(&hub, "desktop", 2),
        ]);
    });
    assert_eq!(hub.active_work()[0].request, "Pending owner text");
    update(&|active| {
        active.trigger = Arc::new(turn(
            &hub,
            "desktop",
            2,
            "Trigger caption",
            "Attachment text",
        ));
    });
    assert_eq!(hub.active_work()[0].request, "Trigger caption");
}
