use super::*;

async fn answer(gui: &mut Gui, prompt: &Value, button: &str) {
    gui.result(
        "answer",
        Some(json!({"prompt_id":prompt["prompt_id"], "button":button})),
    )
    .await;
}

async fn wait_for_update(gui: &Gui, tape: &str) {
    time::timeout(Duration::from_secs(3), async {
        while gui.server.app.approvals.queued_updates(tape) == 0 {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

fn update(messages: &[Message]) -> &str {
    messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::User(text) if text.starts_with("[Approval update: ") => Some(text.as_str()),
            _ => None,
        })
        .expect("approval update in model context")
}

fn pending_id(output: &str) -> &str {
    output
        .strip_prefix("Approval pending (")
        .unwrap()
        .split_once(')')
        .unwrap()
        .0
}

#[tokio::test]
async fn auto_shell_continues_independent_tools_and_injects_mid_turn_output() {
    let temp = Temp::new();
    let note = temp.0.join("attachments/readable.txt");
    fs::create_dir(note.parent().unwrap()).unwrap();
    fs::write(&note, "independent file content").unwrap();
    let gate = Arc::new(Notify::new());
    let script = Script::new([
        Step::Calls(vec![
            call(
                "shell",
                json!({"command":"printf done > marker; printf 'approved result'"}),
            ),
            // A simple deterministic shell call succeeds independently in the same tool batch.
            ToolCall {
                id: "independent".into(),
                ..call("shell", json!({"command":"pwd"}))
            },
        ]),
        Step::Wait(gate.clone(), vec![call("file_read", json!({"path":note}))]),
        Step::Reply("I received the approved result."),
    ]);
    let (mut gui, ready) = Gui::start_auto(&temp, script.clone()).await;
    assert_eq!(ready["features"]["shell"], "auto");
    gui.send("mid-turn", "Check and write the local marker")
        .await;
    let prompt = gui.event("prompt").await;
    assert!(
        prompt["html"]
            .as_str()
            .unwrap()
            .contains("自动审批：Confirm the target.")
    );
    let initial = gui
        .find(|frame| frame["event"] == "tool_finished" && frame["call_id"] == "call-shell")
        .await;
    let id = pending_id(initial["output"].as_str().unwrap());
    assert_eq!(initial["is_error"], false);
    let independent = gui
        .find(|frame| frame["event"] == "tool_finished" && frame["call_id"] == "independent")
        .await;
    assert_eq!(independent["is_error"], false);
    assert!(independent["output"].as_str().unwrap().contains("/home"));
    assert_eq!(gui.event("reasoning").await["step"], 2);
    assert!(!temp.0.join("home/marker").exists());

    answer(&mut gui, &prompt, "allow").await;
    assert!(
        gui.event("prompt_closed").await["html"]
            .as_str()
            .unwrap()
            .contains("已允许")
    );
    wait_for_update(&gui, DESKTOP_TAPE).await;
    assert_eq!(
        fs::read_to_string(temp.0.join("home/marker")).unwrap(),
        "done"
    );
    gate.notify_one();
    let finished = gui.event("turn_finished").await;
    assert_eq!(finished["turn"], "mid-turn");
    assert_eq!(finished["text"], "I received the approved result.");
    {
        let requests = script.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let update = update(&requests[2].messages);
        assert!(update.starts_with(&format!("[Approval update: {id}]")));
        assert!(update.contains("Decision: approved by owner\nStatus: ok\nOutput:\nexit code: 0\nstdout:\napproved result"));
        assert!(!update.contains(INTERJECTION_FRAME));
    }
    let entries = gui
        .server
        .app
        .agent
        .tape(DESKTOP_TAPE)
        .entries()
        .await
        .unwrap();
    let initial = entries
        .iter()
        .find(|entry| matches!(entry.kind, EntryKind::Message(Message::User(_))))
        .unwrap();
    let update_entry = entries
        .iter()
        .find(|entry| entry.meta["source"] == "approval")
        .unwrap();
    assert_eq!(update_entry.meta["run_id"], initial.meta["run_id"]);
    let history = gui.result("history", None).await;
    assert_eq!(history["items"].as_array().unwrap().len(), 2);
    assert_eq!(history["items"][0]["role"], "owner");
    assert_eq!(
        history["items"][1]["trace"]["steps"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(!history.to_string().contains("[Approval update:"));
    assert!(
        gui.saved
            .iter()
            .all(|frame| frame["event"] != "interjected")
    );
    gui.close().await;
}

#[tokio::test]
async fn post_turn_allow_reuses_a_single_card_and_follows_up_in_the_original_topic() {
    let temp = Temp::new();
    let command = "printf approved >> only-once; printf 'the file is ready'";
    let script = Script::new([
        Step::Reply("First topic ready."),
        Step::Calls(vec![
            call("shell", json!({"command":command})),
            ToolCall {
                id: "repeat".into(),
                ..call("shell", json!({"command":command}))
            },
        ]),
        Step::Reply("The action is pending approval."),
        Step::Reply("The file is ready."),
    ]);
    let (mut gui, _) = Gui::start_auto(&temp, script.clone()).await;
    gui.send("other", "Set up the first topic").await;
    assert_eq!(gui.event("turn_finished").await["turn"], "other");
    gui.send("pending", "fourth prompt").await;
    let prompt = gui.event("prompt").await;
    let first = gui.event("tool_finished").await;
    let second = gui.event("tool_finished").await;
    let id = pending_id(first["output"].as_str().unwrap());
    assert_eq!(pending_id(second["output"].as_str().unwrap()), id);
    assert!(
        second["output"]
            .as_str()
            .unwrap()
            .contains("already pending")
    );
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "The action is pending approval."
    );
    assert_eq!(
        gui.result("prompts", None).await["prompts"],
        json!([prompt])
    );
    assert!(!temp.0.join("home/only-once").exists());

    let name = format!("approval-{id}");
    answer(&mut gui, &prompt, "allow").await;
    assert_eq!(
        gui.event("prompt_closed").await["prompt_id"],
        prompt["prompt_id"]
    );
    assert_eq!(
        gui.find(|frame| frame["event"] == "turn_started" && frame["turn"] == name)
            .await["turn"],
        name
    );
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "The file is ready."
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("home/only-once")).unwrap(),
        "approved"
    );

    let topics = &gui.server.app.topics;
    let topic_id = topics
        .lookup_routed_message(DESKTOP_TAPE, "pending")
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    assert_ne!(topic_id, 1);
    let thread = topics.get(DESKTOP_TAPE, topic_id).await.unwrap().unwrap();
    let entries = gui
        .server
        .app
        .agent
        .tape(thread.tape)
        .entries()
        .await
        .unwrap();
    let updates: Vec<_> = entries
        .iter()
        .filter(|entry| entry.meta["source"] == "approval")
        .collect();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].meta["approval_id"], id);
    let original = entries.iter().find(|entry| matches!(&entry.kind, EntryKind::Message(Message::User(text)) if text == "fourth prompt")).unwrap();
    assert_ne!(original.meta["run_id"], updates[0].meta["run_id"]);
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(&entry.kind, EntryKind::Event { name, .. } if name == "shell"))
            .count(),
        1
    );
    let requests = script.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 4);
    assert!(update(&requests[3].messages).contains("stdout:\nthe file is ready"));
    assert!(
        requests[3]
            .messages
            .iter()
            .any(|message| matches!(message, Message::User(text) if text == "fourth prompt"))
    );
    let history = gui.result("history", None).await;
    let items = history["items"].as_array().unwrap();
    assert_eq!(
        items.iter().filter(|item| item["role"] == "owner").count(),
        2
    );
    assert!(
        items
            .iter()
            .any(|item| item["role"] == "cortana" && item["text"] == "The file is ready.")
    );
    assert!(!history.to_string().contains("[Approval update:"));
    assert!(
        gui.saved
            .iter()
            .all(|frame| frame["event"] != "prompt" && frame["event"] != "interjected")
    );
    gui.close().await;
}

#[tokio::test]
async fn approval_arriving_during_the_final_step_is_forwarded_after_the_turn() {
    let temp = Temp::new();
    let gate = Arc::new(Notify::new());
    let script = Script::new([
        shell_call("printf approved-on-final-step"),
        Step::Stream(gate.clone(), "Still working on the status reply."),
        Step::Reply("Approval result received."),
    ]);
    let (mut gui, _) = Gui::start_auto(&temp, script.clone()).await;
    gui.send("final-step", "Report the local check").await;
    let prompt = gui.event("prompt").await;
    assert_eq!(gui.event("text").await["step"], 2);
    answer(&mut gui, &prompt, "allow").await;
    wait_for_update(&gui, DESKTOP_TAPE).await;
    gate.notify_one();
    assert_eq!(gui.event("turn_finished").await["turn"], "final-step");
    let follow_up = gui.event("turn_finished").await;
    assert!(follow_up["turn"].as_str().unwrap().starts_with("approval-"));
    assert_eq!(follow_up["text"], "Approval result received.");
    assert!(
        update(&script.requests.lock().unwrap()[2].messages)
            .contains("stdout:\napproved-on-final-step")
    );
    gui.close().await;
}

#[tokio::test]
async fn post_turn_file_denial_delivers_owner_notes_but_silent_denial_does_not_reply() {
    let temp = Temp::new();
    let silent = temp.0.join("silent.txt");
    let noted = temp.0.join("noted.txt");
    let script = Script::new([
        Step::Calls(vec![
            ToolCall {
                id: "silent-write".into(),
                ..call("file_write", json!({"path":silent, "content":"first"}))
            },
            ToolCall {
                id: "noted-write".into(),
                ..call("file_write", json!({"path":noted, "content":"second"}))
            },
        ]),
        Step::Reply("Both drafts are awaiting approval."),
        Step::Reply("I will keep the originals."),
    ]);
    let (mut gui, _) = Gui::start(&temp, script.clone(), false).await;
    gui.send("files-pending", "Create two local drafts").await;
    let first = gui
        .find(|frame| {
            frame["event"] == "prompt"
                && frame["html"]
                    .as_str()
                    .is_some_and(|html| html.contains("silent.txt"))
        })
        .await;
    let second = gui
        .find(|frame| {
            frame["event"] == "prompt"
                && frame["html"]
                    .as_str()
                    .is_some_and(|html| html.contains("noted.txt"))
        })
        .await;
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "Both drafts are awaiting approval."
    );
    let prompts = gui.result("prompts", None).await;
    let prompts = prompts["prompts"].as_array().unwrap();
    assert_eq!(prompts.len(), 2);
    assert!(prompts.contains(&first) && prompts.contains(&second));

    answer(&mut gui, &first, "deny").await;
    assert!(
        gui.event("prompt_closed").await["html"]
            .as_str()
            .unwrap()
            .ends_with("<b>已拒绝</b>")
    );
    let tape = gui.server.app.agent.tape(DESKTOP_TAPE);
    time::timeout(Duration::from_secs(3), async {
        loop {
            if tape.entries().await.unwrap().iter().any(|entry| matches!(
                &entry.kind, EntryKind::Event { name, data } if name == "file" && data["call_id"] == "silent-write" && data["basis"] == "denied"
            )) { break; }
            time::sleep(Duration::from_millis(5)).await;
        }
    }).await.unwrap();
    let note = "Please keep the originals";
    gui.result(
        "answer",
        Some(json!({"prompt_id":second["prompt_id"], "text":note})),
    )
    .await;
    assert!(
        gui.event("prompt_closed").await["html"]
            .as_str()
            .unwrap()
            .contains(note)
    );
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "I will keep the originals."
    );
    gui.server.app.hub.wait_idle(DESKTOP_TAPE).await;
    let entries = tape.entries().await.unwrap();
    let updates: Vec<_> = entries
        .iter()
        .filter(|entry| entry.meta["source"] == "approval")
        .collect();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].meta["owner_note"], note);
    {
        let requests = script.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let update = update(&requests[2].messages);
        assert!(update.contains("Decision: denied by owner\nStatus: error"));
        assert!(update.contains(note));
        assert!(update.contains("noted.txt"));
    }
    assert!(!silent.exists() && !noted.exists());
    gui.close().await;
}

#[tokio::test]
async fn explicit_stop_closes_unanswered_auto_cards_and_never_executes_the_command() {
    let temp = Temp::new();
    let script = Script::new([
        shell_call("printf cancelled > never-created"),
        Step::Wait(Arc::new(Notify::new()), Vec::new()),
    ]);
    let (mut gui, _) = Gui::start_auto(&temp, script).await;
    gui.send("stop-auto", "Prepare a local file").await;
    let prompt = gui.event("prompt").await;
    assert_eq!(gui.event("reasoning").await["step"], 2);
    assert_eq!(
        gui.result("stop", Some(json!({"turn":"stop-auto"}))).await,
        json!({"stopped":["stop-auto"]})
    );
    assert_eq!(
        gui.event("prompt_closed").await,
        json!({"event":"prompt_closed", "prompt_id":prompt["prompt_id"], "html":null})
    );
    assert_eq!(gui.event("turn_finished").await["cancelled"], true);
    assert_eq!(gui.result("prompts", None).await, json!({"prompts":[]}));
    assert!(!temp.0.join("home/never-created").exists());
    gui.close().await;
}

#[tokio::test]
async fn deferred_file_image_reaches_vision_on_the_follow_up() {
    let temp = Temp::new();
    let path = temp.0.join(".ssh/reviewable.png");
    fs::create_dir(path.parent().unwrap()).unwrap();
    fs::write(&path, b"\x89PNG\r\n\x1a\nfixture").unwrap();
    let script = Script::new([
        Step::Calls(vec![call("file_read", json!({"path":path}))]),
        Step::Reply("Image read needs approval."),
        Step::Reply("I can see the image."),
    ]);
    let (mut gui, _) = Gui::start(&temp, script.clone(), false).await;
    gui.send("image", "Look at the local image").await;
    let prompt = gui.event("prompt").await;
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "Image read needs approval."
    );
    answer(&mut gui, &prompt, "allow").await;
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "I can see the image."
    );
    {
        let requests = script.requests.lock().unwrap();
        assert!(requests[1].user_images.is_empty());
        let attached = requests[2]
            .user_images
            .values()
            .flatten()
            .collect::<Vec<_>>();
        assert_eq!(attached.len(), 1);
        assert_eq!(attached[0].mime_type, "image/png");
        assert!(update(&requests[2].messages).contains("[image image/png"));
    }
    gui.close().await;
}

#[tokio::test]
async fn pending_limit_is_shared_across_topics_and_cards_survive_normal_completion() {
    let temp = Temp::new();
    let writes = |start, end| {
        Step::Calls(
            (start..end)
                .map(|index| ToolCall {
                    id: format!("write-{index}"),
                    ..call(
                        "file_write",
                        json!({"path":temp.0.join(format!("draft-{index}")), "content":"pending"}),
                    )
                })
                .collect(),
        )
    };
    let script = Script::new([
        writes(0, 5),
        Step::Reply("Five pending"),
        writes(5, 9),
        Step::Reply("Three more pending"),
    ]);
    let (mut gui, _) = Gui::start(&temp, script, false).await;
    gui.send("first-set", "Prepare the first set").await;
    gui.event("turn_finished").await;
    assert_eq!(
        gui.result("prompts", None).await["prompts"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    gui.send("second-set", "fourth prompt").await;
    let limit = gui
        .find(|frame| {
            frame["event"] == "tool_finished"
                && frame["turn"] == "second-set"
                && frame["is_error"] == true
        })
        .await;
    assert_eq!(limit["is_error"], true);
    assert!(
        limit["output"]
            .as_str()
            .unwrap()
            .contains("eight pending approvals")
    );
    gui.event("turn_finished").await;
    assert_eq!(
        gui.result("prompts", None).await["prompts"]
            .as_array()
            .unwrap()
            .len(),
        8
    );
    gui.close().await;
}

fn add_background_task(temp: &Temp) {
    let created = now();
    fs::write(temp.0.join("tasks.json"), json!({
        "next_id":2, "tasks":[{"id":1, "origin":"desktop", "prompt":"Run the local background check",
        "created":created, "start":"now", "next":created, "every_minutes":null}]
    }).to_string()).unwrap();
}

#[tokio::test]
async fn auto_task_cancellation_closes_unanswered_cards() {
    let temp = Temp::new();
    add_background_task(&temp);
    let script = Script::new([
        shell_call("printf skipped > cancelled-task"),
        Step::Wait(Arc::new(Notify::new()), Vec::new()),
    ]);
    let (mut gui, _) = Gui::start_auto(&temp, script).await;
    let prompt = gui.event("prompt").await;
    assert_eq!(prompt["source"], json!({"task":1}));
    assert!(gui.server.app.live.is_task_running(1));
    assert_eq!(
        gui.result("task_cancel", Some(json!({"id":1}))).await,
        json!({"cancelled":true})
    );
    assert_eq!(
        gui.event("prompt_closed").await,
        json!({"event":"prompt_closed", "prompt_id":prompt["prompt_id"], "html":null})
    );
    assert!(!gui.server.app.live.is_task_running(1));
    assert!(!temp.0.join("home/cancelled-task").exists());
    gui.close().await;
}

#[tokio::test]
async fn auto_task_card_survives_completion_and_delivers_to_its_conversation() {
    let temp = Temp::new();
    add_background_task(&temp);
    let script = Script::new([
        shell_call("printf confirmed-task-output"),
        Step::Reply("The background check is pending approval."),
        Step::Reply("The approved background check completed."),
    ]);
    let (mut gui, _) = Gui::start_auto(&temp, script.clone()).await;
    let prompt = gui.event("prompt").await;
    assert_eq!(
        gui.event("message").await["text"],
        "[Task #1] The background check is pending approval."
    );
    assert_eq!(
        gui.result("prompts", None).await["prompts"],
        json!([prompt])
    );
    answer(&mut gui, &prompt, "allow").await;
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "The approved background check completed."
    );
    let requests = script.requests.lock().unwrap().clone();
    assert!(update(&requests[2].messages).contains("stdout:\nconfirmed-task-output"));
    let entries = gui
        .server
        .app
        .agent
        .tape(DESKTOP_TAPE)
        .entries()
        .await
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .filter(|entry| entry.meta["source"] == "approval")
            .count(),
        1
    );
    gui.close().await;
}
