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

fn file_ask_rules(temp: &Temp, paths: &[std::path::PathBuf]) {
    fs::write(
        temp.0.join("config.toml"),
        format!(
            "[model]\nname = 'scripted'\n[sleep]\nidle_minutes = 0\n[files]\nask = {}\n",
            json!(paths),
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn auto_shell_continues_independent_tools_and_injects_mid_turn_output() {
    let temp = Temp::new();
    file_ask_rules(&temp, &[temp.0.join("remaining.txt")]);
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
            ToolCall {
                id: "remaining".into(),
                ..call(
                    "file_write",
                    json!({"path": temp.0.join("remaining.txt"), "content": "skip"}),
                )
            },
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
    let prompt = gui
        .find(|frame| {
            frame["event"] == "prompt" && frame["html"].as_str().unwrap().contains("Shell 命令请求")
        })
        .await;
    let remaining = gui
        .find(|frame| {
            frame["event"] == "prompt" && frame["html"].as_str().unwrap().contains("remaining.txt")
        })
        .await;

    assert!(
        prompt["html"]
            .as_str()
            .unwrap()
            .contains("原因：Confirm the target.")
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
        assert!(update.contains("Remaining pending approvals in this topic: 1"));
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
    answer(&mut gui, &remaining, "deny").await;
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
    gui.server
        .app
        .approvals
        .batch_window(Duration::from_secs(20), Duration::from_secs(50));
    gui.send("other", "Set up the first topic").await;
    assert_eq!(gui.event("turn_finished").await["turn"], "other");
    gui.send("pending", "fourth prompt").await;
    let prompt = gui.event("prompt").await;
    let first = gui.event("tool_finished").await;
    let second = gui.event("tool_finished").await;
    let id = pending_id(first["output"].as_str().unwrap());
    assert_eq!(pending_id(second["output"].as_str().unwrap()), id);
    assert_eq!(
        [&first, &second]
            .into_iter()
            .filter(|frame| {
                frame["output"]
                    .as_str()
                    .unwrap()
                    .contains("already pending")
            })
            .count(),
        1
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
        shell_call("printf approved-on-final-step; :"),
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
    file_ask_rules(&temp, &[silent.clone(), noted.clone()]);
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
    let path = temp.0.join("reviewable.png");
    file_ask_rules(&temp, std::slice::from_ref(&path));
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
    file_ask_rules(
        &temp,
        &(0..9)
            .map(|index| temp.0.join(format!("draft-{index}")))
            .collect::<Vec<_>>(),
    );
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
        shell_call("printf confirmed-task-output; :"),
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

#[tokio::test]
async fn synchronous_topic_shell_and_file_grants_are_used_by_later_calls() {
    let temp = Temp::new();
    let work = Temp::new();
    fs::write(
        temp.0.join("config.toml"),
        "[model]\nname = \"scripted\"\n[sleep]\nidle_minutes = 0\n[files]\napproval = \"ask\"\n",
    )
    .unwrap();
    let first = work.0.join("first.txt");
    let second = work.0.join("second.txt");
    let nested = work.0.join("nested/draft.txt");
    let secret = work.0.join(".env");
    let command = "printf approved >> marker";
    let writes = |path: &std::path::Path| {
        Step::Calls(vec![call(
            "file_write",
            json!({"path":path, "content":"done"}),
        )])
    };
    let script = Script::new([
        shell_call(command),
        shell_call(&format!("  {command}  ")),
        writes(&first),
        writes(&second),
        writes(&nested),
        writes(&secret),
        Step::Reply("Handled the local work."),
    ]);
    let (mut gui, _) = Gui::start(&temp, script, true).await;
    gui.send("topic-fixture", "Prepare the local files").await;
    let shell = gui.event("prompt").await;
    assert!(
        shell["html"]
            .as_str()
            .unwrap()
            .contains("中的命令 printf approved")
    );
    assert_eq!(shell["buttons"][0][1]["data"], "session");
    assert_eq!(shell["buttons"][0][1]["label"], "暂时允许");
    assert!(!shell["html"].as_str().unwrap().contains("话题"));
    answer(&mut gui, &shell, "session").await;
    let closed = gui.event("prompt_closed").await;
    assert!(closed["html"].as_str().unwrap().contains("已暂时允许"));
    assert!(!closed["html"].as_str().unwrap().contains("话题"));

    let file = gui.event("prompt").await;
    assert!(file["html"].as_str().unwrap().contains("及其子树"));
    assert!(!file["html"].as_str().unwrap().contains("话题"));
    assert_eq!(file["buttons"][0][1]["data"], "session");
    answer(&mut gui, &file, "session").await;
    let sensitive = gui.event("prompt").await;
    assert!(sensitive["html"].as_str().unwrap().contains(".env"));
    assert_eq!(sensitive["buttons"][0].as_array().unwrap().len(), 2);
    answer(&mut gui, &sensitive, "deny").await;

    assert_eq!(
        gui.event("turn_finished").await["text"],
        "Handled the local work."
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("home/marker")).unwrap(),
        "approvedapproved"
    );
    assert!(first.exists() && second.exists() && nested.exists() && !secret.exists());
    let entries = gui
        .server
        .app
        .agent
        .tape(DESKTOP_TAPE)
        .entries()
        .await
        .unwrap();
    for event in ["shell", "file"] {
        assert_eq!(
            entries
                .iter()
                .filter(
                    |entry| matches!(&entry.kind, EntryKind::Event { name, data }
            if name == event && data["basis"] == "owner_topic")
                )
                .count(),
            if event == "file" { 2 } else { 1 }
        );
    }
    gui.close().await;
}

#[tokio::test]
async fn deferred_script_topic_grants_match_the_digest_on_every_call() {
    let temp = Temp::new();
    let command = "sh ./check.sh";
    let script = Script::new([
        shell_call(command),
        Step::Reply("Waiting for approval."),
        Step::Reply("First run approved."),
        shell_call("sh ./check.sh more"),
        Step::Reply("The script ran again."),
        shell_call("sh ./check.sh more"),
        Step::Reply("The changed script needs approval."),
    ]);
    let (mut gui, _) = Gui::start_auto(&temp, script).await;
    let file = temp.0.join("home/check.sh");
    fs::write(&file, "printf draft >> marker\n").unwrap();
    gui.send("script-1", "Run the script").await;
    let prompt = gui.event("prompt").await;
    assert!(
        prompt["html"]
            .as_str()
            .unwrap()
            .contains("check.sh（脚本内容不变时）")
    );
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "Waiting for approval."
    );
    fs::write(&file, "printf run >> marker\n").unwrap();
    answer(&mut gui, &prompt, "session").await;
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "First run approved."
    );

    gui.send("script-2", "Run the script again").await;
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "The script ran again."
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("home/marker")).unwrap(),
        "runrun"
    );

    fs::write(&file, "printf changed >> marker\n").unwrap();
    gui.send("script-3", "Check the changed script").await;
    let changed = gui.event("prompt").await;
    assert_eq!(changed["buttons"][0][1]["data"], "session");
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "The changed script needs approval."
    );
    assert_eq!(
        fs::read_to_string(temp.0.join("home/marker")).unwrap(),
        "runrun"
    );
    answer(&mut gui, &changed, "deny").await;
    gui.close().await;
}

async fn wait_for_buffer(gui: &Gui, count: usize) {
    time::timeout(Duration::from_secs(3), async {
        while gui.server.app.approvals.buffered_updates(DESKTOP_TAPE) != count {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn post_turn_batch_flushes_when_the_last_card_closes_and_keeps_both_images() {
    let temp = Temp::new();
    let fixtures = [
        ("png", b"\x89PNG\r\n\x1a\nimage".as_slice()),
        ("gif", b"GIF89a_image".as_slice()),
    ];
    file_ask_rules(
        &temp,
        &["file-0.png", "file-1.gif", "no-write"].map(|name| temp.0.join(name)),
    );
    let mut calls = Vec::new();
    for (index, (ext, data)) in fixtures.into_iter().enumerate() {
        let path = temp.0.join(format!("file-{index}.{ext}"));
        fs::write(&path, data).unwrap();
        calls.push(ToolCall {
            id: format!("file-{index}"),
            ..call("file_read", json!({"path":path}))
        });
    }
    calls.push(call(
        "file_write",
        json!({"path": temp.0.join("no-write"), "content":"skip"}),
    ));
    let script = Script::new([
        Step::Calls(calls),
        Step::Reply("The three operations need approval."),
        Step::Reply("Two images received."),
    ]);
    let (mut gui, _) = Gui::start(&temp, script.clone(), false).await;
    gui.server
        .app
        .approvals
        .batch_window(Duration::from_secs(20), Duration::from_secs(50));
    gui.send("batch", "Check two images and prepare a draft")
        .await;
    let png = gui
        .find(|frame| {
            frame["event"] == "prompt" && frame["html"].as_str().unwrap().contains("file-0.png")
        })
        .await;
    let gif = gui
        .find(|frame| {
            frame["event"] == "prompt" && frame["html"].as_str().unwrap().contains("file-1.gif")
        })
        .await;
    let draft = gui
        .find(|frame| {
            frame["event"] == "prompt" && frame["html"].as_str().unwrap().contains("no-write")
        })
        .await;
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "The three operations need approval."
    );
    gui.server.app.hub.wait_idle(DESKTOP_TAPE).await;

    answer(&mut gui, &png, "allow").await;
    wait_for_buffer(&gui, 1).await;
    answer(&mut gui, &gif, "allow").await;
    wait_for_buffer(&gui, 2).await;
    assert_eq!(script.requests.lock().unwrap().len(), 2);

    answer(&mut gui, &draft, "deny").await;
    assert_eq!(
        gui.event("turn_finished").await["text"],
        "Two images received."
    );
    {
        let requests = script.requests.lock().unwrap();
        let text = update(&requests[2].messages);
        assert_eq!(text.matches("[Approval update: ").count(), 2);
        assert!(!text.contains("Remaining pending approvals"));
        let images = requests[2]
            .user_images
            .values()
            .flatten()
            .map(|image| image.mime_type.as_str())
            .collect::<Vec<_>>();
        assert_eq!(images, ["image/png", "image/gif"]);
    }
    let entries = gui
        .server
        .app
        .agent
        .tape(DESKTOP_TAPE)
        .entries()
        .await
        .unwrap();
    let updates = entries
        .iter()
        .filter(|entry| entry.meta["source"] == "approval")
        .collect::<Vec<_>>();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].meta["approval_ids"].as_array().unwrap().len(), 2);
    assert_eq!(updates[0].meta["file_images"].as_array().unwrap().len(), 2);
    assert!(updates[0].meta["file_image"].is_null());
    let history = gui.result("history", None).await;
    assert_eq!(
        history["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["role"] == "owner")
            .count(),
        1
    );
    assert!(!history.to_string().contains("[Approval update:"));
    gui.close().await;
}

#[tokio::test]
async fn new_owner_input_flushes_a_batch_and_explicit_stop_discards_an_idle_batch() {
    for stop in [false, true] {
        let temp = Temp::new();
        file_ask_rules(&temp, &["first", "second"].map(|name| temp.0.join(name)));
        let script = Script::new([
            Step::Calls(
                ["first", "second"]
                    .map(|name| ToolCall {
                        id: name.to_owned(),
                        ..call(
                            "file_write",
                            json!({"path":temp.0.join(name),"content":"draft"}),
                        )
                    })
                    .into(),
            ),
            Step::Reply("Awaiting two approvals."),
            Step::Reply("Follow-up."),
            Step::Reply("Read the owner's update."),
        ]);
        let (mut gui, _) = Gui::start(&temp, script.clone(), false).await;
        gui.server
            .app
            .approvals
            .batch_window(Duration::from_secs(20), Duration::from_secs(60));
        gui.send("before", "Prepare two drafts").await;
        let first = gui
            .find(|frame| {
                frame["event"] == "prompt" && frame["html"].as_str().unwrap().contains("/first")
            })
            .await;
        let second = gui
            .find(|frame| {
                frame["event"] == "prompt" && frame["html"].as_str().unwrap().contains("/second")
            })
            .await;
        assert_eq!(
            gui.event("turn_finished").await["text"],
            "Awaiting two approvals."
        );
        gui.server.app.hub.wait_idle(DESKTOP_TAPE).await;
        answer(&mut gui, &first, "allow").await;
        wait_for_buffer(&gui, 1).await;
        if stop {
            gui.result("stop", None).await;
            assert_eq!(gui.server.app.approvals.buffered_updates(DESKTOP_TAPE), 0);
            assert_eq!(script.requests.lock().unwrap().len(), 2);
        } else {
            gui.send("after", "I have a follow-up").await;
            assert_eq!(gui.event("turn_finished").await["text"], "Follow-up.");
            let requests = script.requests.lock().unwrap();
            assert!(
                update(&requests[2].messages)
                    .contains("Remaining pending approvals in this topic: 1")
            );
        }
        answer(&mut gui, &second, "deny").await;
        gui.close().await;
    }
}

#[tokio::test]
async fn desktop_mcp_cards_return_pending_and_deduplicate_only_the_same_subject() {
    use cortana_mcp::{
        Approval, ApprovalRequest, DeferredDecision, DeferredResult, Owner, ResourceTarget, Target,
    };

    let temp = Temp::new();
    let (mut gui, _) = Gui::start(&temp, Script::new([]), false).await;
    let app = gui.server.app.clone();
    let owners = gui.server.outbox.0.clone();
    let registered = app
        .approvals
        .register_turn(DESKTOP_TAPE, DESKTOP_TAPE, "mcp-fixture");
    let run = RunContext {
        run_id: "mcp-fixture".into(),
        tape: app.agent.tape(DESKTOP_TAPE),
        state: Arc::new(serde_json::Map::from_iter([(
            crate::hub::TURN_STATE_KEY.into(),
            json!("mcp-fixture"),
        )])),
        step: 1,
    };
    let args = json!({"element":"fixture"});
    let mut request = ApprovalRequest {
        server: "offline",
        server_description: None,
        sites: true,
        can_remember: true,
        reason: None,
        target: Target {
            name: "inspect",
            title: None,
            description: "Mock browser reader",
            arguments: &args,
            site: Some("example.test"),
            page: Some("https://example.test/a"),
            read_only: true,
            destructive: false,
            open_world: true,
            resource: None,
        },
    };
    let Approval::Pending(site) = time::timeout(
        Duration::from_secs(2),
        Owner::approve(&*owners, &run, &request),
    )
    .await
    .unwrap() else {
        panic!("tool must return pending")
    };
    let card = gui.event("prompt").await;
    assert_eq!(
        card["buttons"],
        json!([
            [{"label":"允许","data":"session"}, {"label":"始终允许此网站","data":"site"}],
            [{"label":"拒绝","data":"deny"}]
        ])
    );
    assert!(
        matches!(Owner::approve(&*owners, &run, &request).await, Approval::AlreadyPending { id } if id == site.id)
    );
    let reviewed = ApprovalRequest {
        can_remember: false,
        reason: Some("可能修改网站数据"),
        ..request
    };
    let Approval::Pending(once) = Owner::approve(&*owners, &run, &reviewed).await else {
        panic!("a single-use approval needs its own card")
    };
    let once_card = gui.event("prompt").await;
    assert_ne!(once.id, site.id);
    assert!(once_card.to_string().contains("原因：可能修改网站数据"));
    assert_eq!(
        once_card["buttons"],
        json!([[
            {"label":"允许","data":"allow"}, {"label":"拒绝","data":"deny"}
        ]])
    );
    request.target.page = Some("https://example.test/b");
    let Approval::Pending(second) = Owner::approve(&*owners, &run, &request).await else {
        panic!("different page needs a separate card")
    };
    let second_card = gui.event("prompt").await;
    assert_ne!(second.id, site.id);

    let uri = "notes://sample";
    request.target.site = None;
    request.target.page = None;
    request.sites = false;
    request.target.resource = Some(ResourceTarget {
        uri,
        template: None,
        size: None,
        truncated: false,
    });
    let Approval::Pending(read) = Owner::approve(&*owners, &run, &request).await else {
        panic!("resource must return pending")
    };
    let read_card = gui.event("prompt").await;
    assert_eq!(read_card["buttons"][0][1]["data"], "always");
    assert!(
        matches!(Owner::approve(&*owners, &run, &request).await, Approval::AlreadyPending { id } if id == read.id)
    );

    answer(&mut gui, &card, "site").await;
    assert!(matches!(
        site.decision.await.unwrap(),
        DeferredDecision::AllowSite
    ));
    answer(&mut gui, &once_card, "deny").await;
    assert!(matches!(
        once.decision.await.unwrap(),
        DeferredDecision::Deny(None)
    ));
    answer(&mut gui, &second_card, "deny").await;
    assert!(matches!(
        second.decision.await.unwrap(),
        DeferredDecision::Deny(None)
    ));
    answer(&mut gui, &read_card, "always").await;
    assert!(matches!(
        read.decision.await.unwrap(),
        DeferredDecision::AllowAlways
    ));
    for (result, approved) in [
        (site.result, true),
        (once.result, false),
        (second.result, false),
        (read.result, true),
    ] {
        result
            .send(DeferredResult {
                approved,
                owner_note: None,
                output: "offline fixture".into(),
                is_error: !approved,
            })
            .unwrap();
    }
    time::timeout(Duration::from_secs(3), async {
        while app.approvals.queued_updates(DESKTOP_TAPE) < 4 {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    registered.finish(false);
    gui.close().await;
}

fn mcp_site_request(args: &Value) -> cortana_mcp::ApprovalRequest<'_> {
    cortana_mcp::ApprovalRequest {
        server: "edge",
        server_description: None,
        sites: true,
        can_remember: true,
        reason: None,
        target: cortana_mcp::Target {
            name: "browser_click",
            title: None,
            description: "",
            arguments: args,
            site: Some("example.test:8443"),
            page: Some("https://example.test:8443/home"),
            read_only: false,
            destructive: false,
            open_world: true,
            resource: None,
        },
    }
}

#[tokio::test]
async fn desktop_browser_access_allows_routine_actions_and_prompts_once_for_changes() {
    let temp = Temp::new();
    let server = temp.0.join("browser-fixture.sh");
    fs::write(&server, r#"
reply() { printf '{"jsonrpc":"2.0","id":%s,%s}\n' "$id" "$1"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"server/discover"'*)
      reply '"error":{"code":-32601,"message":"Method not found"}' ;;
    *'"method":"initialize"'*)
      reply '"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"browser-fixture","version":"1"}}' ;;
    *'"method":"tools/list"'*)
      reply '"result":{"tools":[{"name":"browser_navigate","inputSchema":{"type":"object"}},{"name":"browser_click","inputSchema":{"type":"object"}},{"name":"browser_evaluate","inputSchema":{"type":"object"}}]}' ;;
    *'"method":"tools/call"'*)
      case "$line" in
        *'"name":"browser_navigate"'*) output='### Open tabs\n- 0: (current) [Fixture](https://example.test/profile)' ;;
        *'"element":"Save profile"'*) output='Saved profile' ;;
        *'"name":"browser_click"'*) output='Expanded details' ;;
        *'"name":"browser_evaluate"'*) output='Profile' ;;
      esac
      reply "\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"$output\"}]}" ;;
  esac
done
"#).unwrap();
    fs::write(
        temp.0.join("config.toml"),
        format!(
            "[model]\nname = 'scripted'\n[sleep]\nidle_minutes = 0\n[mcp.servers.edge]\ncommand = '/bin/sh'\nargs = [{}]\nsites = true\n",
            json!(server),
        ),
    ).unwrap();

    let resume_after_access = Arc::new(Notify::new());
    let resume_after_save = Arc::new(Notify::new());
    let action = |id: &str, name: &str, args: Value| ToolCall {
        id: id.into(),
        ..call(
            "mcp_call",
            json!({"name":format!("edge__{name}"),"arguments":args}),
        )
    };
    let conversation = Script::new([
        Step::Calls(vec![action(
            "navigate",
            "browser_navigate",
            json!({"url":"https://example.test/profile"}),
        )]),
        Step::Wait(
            resume_after_access.clone(),
            vec![action(
                "expand",
                "browser_click",
                json!({"element":"Expand details"}),
            )],
        ),
        Step::Calls(vec![action(
            "read-title",
            "browser_evaluate",
            json!({"function":"() => document.title"}),
        )]),
        Step::Calls(vec![action(
            "save",
            "browser_click",
            json!({"element":"Save profile"}),
        )]),
        Step::Wait(resume_after_save.clone(), vec![]),
    ]);
    let (mut gui, _) = Gui::start(&temp, conversation, false).await;
    let fast = Script::new([
        Step::Reply("allow"),
        Step::Reply("allow"),
        Step::Reply("ask"),
    ]);
    let review = Script::new([Step::Reply(
        r#"{"decision":"ask","reason":"此操作会保存个人资料"}"#,
    )]);
    gui.server.outbox.0.set_browser_judge(AutoJudge::TwoStage {
        fast: fast.clone(),
        review: review.clone(),
    });

    gui.send(
        "browser-turn",
        "Open my profile, read it and save the changes.",
    )
    .await;
    let site = gui.event("prompt").await;
    let site_html = site["html"].as_str().unwrap();
    assert!(
        site_html.starts_with("<b>网站访问请求</b>\n网站：example.test\n"),
        "{site_html}"
    );
    assert!(
        site_html.contains("目标地址：https://example.test/profile"),
        "{site_html}"
    );
    assert!(!site_html.contains("MCP 工具请求"), "{site_html}");
    assert!(!site_html.contains("工具："), "{site_html}");
    assert!(!site_html.contains("参数："), "{site_html}");
    assert_eq!(
        site["buttons"][0][0],
        json!({"label":"允许","data":"session"})
    );
    gui.find(|frame| frame["event"] == "reasoning" && frame["step"] == 2)
        .await;
    answer(&mut gui, &site, "session").await;
    wait_for_update(&gui, DESKTOP_TAPE).await;
    resume_after_access.notify_one();

    for (id, expected) in [("expand", "Expanded details"), ("read-title", "Profile")] {
        let finished = gui
            .find(|frame| frame["event"] == "tool_finished" && frame["call_id"] == id)
            .await;
        assert_eq!(finished["is_error"], false);
        assert_eq!(finished["output"], expected);
    }
    let save = gui.event("prompt").await;
    let html = save["html"].as_str().unwrap();
    assert!(
        html.starts_with("<b>网站敏感操作确认</b>\n网站：example.test\n"),
        "{html}"
    );
    assert!(!html.contains("MCP 工具请求"), "{html}");
    assert!(!html.contains("工具："), "{html}");
    assert!(!html.contains('⚠'), "{html}");
    assert!(html.contains("原因：此操作会保存个人资料"), "{html}");
    assert!(
        html.contains("当前页面：https://example.test/profile"),
        "{html}"
    );
    assert_eq!(
        save["buttons"],
        json!([[
            {"label":"允许","data":"allow"}, {"label":"拒绝","data":"deny"}
        ]])
    );
    let pending = gui
        .find(|frame| frame["event"] == "tool_finished" && frame["call_id"] == "save")
        .await;
    assert!(
        pending["output"]
            .as_str()
            .unwrap()
            .starts_with("Approval pending (")
    );
    gui.find(|frame| frame["event"] == "reasoning" && frame["step"] == 5)
        .await;
    answer(&mut gui, &save, "allow").await;
    wait_for_update(&gui, DESKTOP_TAPE).await;
    resume_after_save.notify_one();
    assert_eq!(gui.event("turn_finished").await["turn"], "browser-turn");

    let entries = gui
        .server
        .app
        .agent
        .tape(DESKTOP_TAPE)
        .entries()
        .await
        .unwrap();
    let calls = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Event { name, data } if name == "mcp_call" => Some((
                data["tool"].as_str().unwrap(),
                data["approval"].as_str().unwrap(),
                data["is_error"].as_bool().unwrap(),
            )),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        calls,
        [
            ("browser_navigate", "owner", false),
            ("browser_click", "site_topic", false),
            ("browser_evaluate", "site_topic", false),
            ("browser_click", "owner", false),
        ]
    );
    assert_eq!(fast.requests.lock().unwrap().len(), 3);
    assert_eq!(review.requests.lock().unwrap().len(), 1);
    assert!(!temp.0.join("mcp-approvals.json").exists());
    gui.close().await;
}

#[tokio::test]
async fn desktop_mcp_topic_site_choices_are_scoped_to_the_originating_topic_or_task() {
    use cortana_mcp::{Approval, DeferredDecision, Owner};

    let temp = Temp::new();
    add_background_task(&temp);
    let finish_task = Arc::new(Notify::new());
    let script = Script::new([Step::Stream(finish_task.clone(), "Task finished.")]);
    let (mut gui, _) = Gui::start(&temp, script, false).await;
    let app = gui.server.app.clone();
    let owners = gui.server.outbox.0.clone();
    let topic_run = RunContext {
        run_id: "site-topic".into(),
        tape: app.agent.tape("desktop~t2"),
        state: Arc::new(serde_json::Map::from_iter([
            (crate::hub::TURN_STATE_KEY.into(), json!("site-topic")),
            (cortana_live::ORIGIN.into(), json!(DESKTOP_TAPE)),
        ])),
        step: 1,
    };
    let registered = app
        .approvals
        .register_turn(topic_run.tape.name(), DESKTOP_TAPE, "site-topic");
    let args = json!({});
    let mut request = mcp_site_request(&args);
    request.can_remember = false;
    let Approval::Pending(asked) = Owner::approve(&*owners, &topic_run, &request).await else {
        panic!("expected a pending approval")
    };
    let card = gui.event("prompt").await;
    assert!(card.to_string().contains("原因：规则要求每次询问"));
    assert_eq!(card["buttons"][0].as_array().unwrap().len(), 2);
    assert_eq!(card["buttons"][0][0]["data"], "allow");
    assert_eq!(card["buttons"][0][1]["data"], "deny");
    answer(&mut gui, &card, "deny").await;
    assert!(matches!(
        asked.decision.await.unwrap(),
        DeferredDecision::Deny(None)
    ));
    drop(asked.result);

    let task_tape = app.agent.tape("cortana:task:1");
    let task_run_id = time::timeout(Duration::from_secs(3), async {
        loop {
            for entry in task_tape.entries().await.unwrap() {
                if let EntryKind::Message(Message::User(_)) = entry.kind
                    && let Some(run_id) = entry.meta["run_id"].as_str()
                {
                    return run_id.to_owned();
                }
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let task_run = RunContext {
        run_id: task_run_id,
        tape: task_tape,
        state: Arc::new(serde_json::Map::from_iter([
            (cortana_live::TASK_ID.into(), json!(1)),
            (cortana_live::ORIGIN.into(), json!(DESKTOP_TAPE)),
        ])),
        step: 1,
    };
    for run in [&topic_run, &task_run] {
        // Different arguments from the explicit ask keep this a distinct approval.
        let args = json!({"element":"open"});
        let request = mcp_site_request(&args);
        let Approval::Pending(pending) = Owner::approve(&*owners, run, &request).await else {
            panic!("expected a pending site approval")
        };
        let card = gui.event("prompt").await;
        assert!(card.to_string().contains(
            "允许：在当前上下文或该后台任务内放行 example.test:8443 及其子域名上的常规浏览与交互（提交敏感信息、修改数据或上传文件时仍会询问）"
        ));
        assert!(!card.to_string().contains("话题"));
        assert!(!card.to_string().contains("本次会话"));
        answer(&mut gui, &card, "session").await;
        assert!(matches!(
            pending.decision.await.unwrap(),
            DeferredDecision::Allow
        ));
        drop(pending.result);
        assert!(owners.is_site_allowed(run, "edge", "example.test:8443"));
        assert!(owners.is_site_allowed(run, "edge", "sub.example.test:8443"));
        for (server, site) in [
            ("edge", "example.test"),
            ("edge", "other.test:8443"),
            ("other", "example.test:8443"),
        ] {
            assert!(!owners.is_site_allowed(run, server, site));
        }
        let mut other = run.clone();
        other.tape = app.agent.tape("desktop~t3");
        assert!(!owners.is_site_allowed(&other, "edge", "example.test:8443"));
    }
    finish_task.notify_one();
    assert_eq!(
        gui.event("message").await["text"],
        "[Task #1] Task finished."
    );
    assert!(!owners.is_site_allowed(&task_run, "edge", "example.test:8443"));

    registered.finish(true);
    assert!(owners.is_site_allowed(&topic_run, "edge", "example.test:8443"));
    let mut different_origin = topic_run.clone();
    Arc::make_mut(&mut different_origin.state).insert(cortana_live::ORIGIN.into(), json!("cli"));
    assert!(!owners.is_site_allowed(&different_origin, "edge", "example.test:8443"));
    app.approvals.cancel_conversation(DESKTOP_TAPE);
    assert!(!owners.is_site_allowed(&topic_run, "edge", "example.test:8443"));
    assert!(!temp.0.join("mcp-approvals.json").exists());
    gui.close().await;
}

#[tokio::test]
async fn terminal_mcp_topic_site_choice_records_an_in_memory_grant() {
    use crate::terminal::Terminal;
    use cortana_mcp::{Approval, Owner};

    let temp = Temp::new();
    let (gui, _) = Gui::start(&temp, Script::new([]), false).await;
    let app = gui.server.app.clone();
    let terminal = Terminal::default();
    let owners = Owners::new(None, Some(terminal.clone()));
    owners.bind_app(&app);
    let run = RunContext {
        run_id: "terminal-site".into(),
        tape: app.agent.tape("cli~t2"),
        state: Arc::new(serde_json::Map::from_iter([
            (crate::hub::TURN_STATE_KEY.into(), json!("terminal-site")),
            (cortana_live::ORIGIN.into(), json!("cli")),
        ])),
        step: 1,
    };
    let registered = app
        .approvals
        .register_turn(run.tape.name(), "cli", "terminal-site");
    let args = json!({});
    let request = mcp_site_request(&args);
    let input = async {
        while !terminal.answer_prompt("1") {
            tokio::task::yield_now().await;
        }
    };
    let (decision, ()) = time::timeout(Duration::from_secs(2), async {
        tokio::join!(Owner::approve(&owners, &run, &request), input)
    })
    .await
    .unwrap();
    assert!(matches!(decision, Approval::Allow));
    registered.finish(true);
    assert!(owners.is_site_allowed(&run, "edge", "sub.example.test:8443"));
    assert!(!temp.0.join("mcp-approvals.json").exists());
    app.approvals.cancel_conversation("cli");
    assert!(!owners.is_site_allowed(&run, "edge", "sub.example.test:8443"));
    gui.close().await;
}

#[tokio::test]
async fn desktop_background_task_deferred_approval_cleans_up_tabs_on_follow_up_and_drop() {
    #[derive(Clone, Copy, Debug)]
    enum Scenario {
        FollowUp,
        DropBeforeDelivery,
        AbortFollowUp,
    }

    for scenario in [
        Scenario::FollowUp,
        Scenario::DropBeforeDelivery,
        Scenario::AbortFollowUp,
    ] {
        let temp = Temp::new();
        add_background_task(&temp);
        let server = temp.0.join("tabs-fixture.sh");
        let calls_log = temp.0.join("calls.log");
        let state_file = temp.0.join("tab-url.txt");
        let release_file = temp.0.join("release-navigate");
        if !matches!(scenario, Scenario::DropBeforeDelivery) {
            fs::write(&release_file, "").unwrap();
        }
        fs::write(
            &server,
            format!(
                r####"
log={log}
state={state}
release={release}
reply() {{ printf '{{"jsonrpc":"2.0","id":%s,%s}}\n' "$id" "$1"; }}
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"server/discover"'*)
      reply '"error":{{"code":-32601,"message":"Method not found"}}' ;;
    *'"method":"initialize"'*)
      reply '"result":{{"protocolVersion":"2025-11-25","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"tabs-fixture","version":"1"}}}}' ;;
    *'"method":"tools/list"'*)
      reply '"result":{{"tools":[{{"name":"browser_tabs","inputSchema":{{"type":"object"}}}},{{"name":"browser_navigate","inputSchema":{{"type":"object"}}}}]}}' ;;
    *'"method":"tools/call"'*)
      case "$line" in
        *'"action":"new"'*)
          printf 'new\n' >> "$log"
          printf 'about:blank' > "$state"
          output='### Open tabs\n- 0: [Owner](https://owner.test/)\n- 1: (current) [New](about:blank)' ;;
        *'"name":"browser_navigate"'*)
          printf 'navigate\n' >> "$log"
          while [ ! -f "$release" ]; do sleep 0.01; done
          printf 'https://example.test/task' > "$state"
          output='### Open tabs\n- 0: [Owner](https://owner.test/)\n- 1: (current) [Task](https://example.test/task)' ;;
        *'"action":"list"'*)
          printf 'list\n' >> "$log"
          if [ -f "$state" ]; then
            url=$(cat "$state")
            output="### Result\n- 0: [Owner](https://owner.test/)\n- 1: (current) [Task]($url)"
          else
            output='### Result\n- 0: (current) [Owner](https://owner.test/)'
          fi ;;
        *'"action":"close"'*'"index":1'*)
          printf 'close:1\n' >> "$log"
          rm -f "$state"
          output='### Result\n- 0: (current) [Owner](https://owner.test/)' ;;
        *'"action":"close"'*)
          printf 'close:other\n' >> "$log"
          output='### Result\n- 0: (current) [Owner](https://owner.test/)' ;;
      esac
      reply "\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"$output\"}}]}}" ;;
  esac
done
"####,
                log = json!(calls_log),
                state = json!(state_file),
                release = json!(release_file),
            ),
        )
        .unwrap();
        fs::write(
            temp.0.join("config.toml"),
            format!(
                "[model]\nname = 'scripted'\n[sleep]\nidle_minutes = 0\n[mcp.servers.edge]\ncommand = '/bin/sh'\nargs = [{}]\nsites = true\n",
                json!(server),
            ),
        )
        .unwrap();

        let action = |id: &str, name: &str, args: Value| ToolCall {
            id: id.into(),
            ..call(
                "mcp_call",
                json!({"name":format!("edge__{name}"),"arguments":args}),
            )
        };
        let mut steps = vec![
            Step::Calls(vec![action(
                "open-tab",
                "browser_tabs",
                json!({"action":"new"}),
            )]),
            Step::Calls(vec![action(
                "visit",
                "browser_navigate",
                json!({"url":"https://example.test/task"}),
            )]),
            Step::Reply("Task finished waiting for approval."),
        ];
        match scenario {
            Scenario::FollowUp => steps.push(Step::Reply("Follow-up completed.")),
            Scenario::DropBeforeDelivery => (),
            Scenario::AbortFollowUp => {
                steps.push(Step::Stream(Arc::new(Notify::new()), "Working..."));
            }
        }
        let expected_steps = steps.len();
        let script = Script::new(steps);
        let (mut gui, _) = Gui::start(&temp, script.clone(), false).await;
        let app = gui.server.app.clone();

        let prompt = gui.event("prompt").await;
        assert_eq!(prompt["source"], json!({"task":1}));
        assert_eq!(
            gui.event("message").await["text"],
            "[Task #1] Task finished waiting for approval."
        );
        // The task ended with a pending approval, so its tab stays open for now.
        let before = fs::read_to_string(&calls_log).unwrap_or_default();
        assert!(before.lines().any(|line| line == "new"), "{before}");
        assert!(!before.contains("close:"), "{before}");

        let wait_for_call = |call: &'static str| {
            let calls_log = &calls_log;
            async move {
                time::timeout(Duration::from_secs(3), async {
                    while !fs::read_to_string(calls_log)
                        .unwrap_or_default()
                        .lines()
                        .any(|line| line == call)
                    {
                        time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "{scenario:?}: missing {call}, log={:?}",
                        fs::read_to_string(calls_log).unwrap_or_default()
                    )
                });
            }
        };
        answer(&mut gui, &prompt, "session").await;
        match scenario {
            Scenario::FollowUp => {
                let finished = gui.event("turn_finished").await;
                assert!(finished["turn"].as_str().unwrap().starts_with("approval-"));
                assert_eq!(finished["text"], "Follow-up completed.");
            }
            Scenario::DropBeforeDelivery => {
                // Remove the approval while its tool call is waiting to reply.
                wait_for_call("navigate").await;
                app.hub.cancel_conversation(&app, DESKTOP_TAPE).await;
                fs::write(&release_file, "").unwrap();
            }
            Scenario::AbortFollowUp => {
                let delta = gui
                    .find(|frame| frame["event"] == "text" && frame["delta"] == "Working...")
                    .await;
                assert!(delta["turn"].as_str().unwrap().starts_with("approval-"));
                let before_abort = fs::read_to_string(&calls_log).unwrap();
                assert!(!before_abort.contains("close:"), "{before_abort}");
                app.hub.cancel_conversation(&app, DESKTOP_TAPE).await;
                let finished = gui.event("turn_finished").await;
                assert_eq!(finished["turn"], delta["turn"]);
                assert_eq!(finished["cancelled"], true);
            }
        }

        wait_for_call("close:1").await;
        gui.close().await;
        let log = fs::read_to_string(&calls_log).unwrap();
        assert!(log.lines().any(|line| line == "navigate"), "{log}");
        assert_eq!(
            log.lines()
                .filter(|line| line.starts_with("close:"))
                .collect::<Vec<_>>(),
            ["close:1"],
            "{scenario:?}: {log}"
        );
        assert_eq!(script.requests.lock().unwrap().len(), expected_steps);
    }
}
