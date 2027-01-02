use super::*;

fn fixture_shell() -> &'static std::path::Path {
    #[cfg(windows)]
    return crate::test_support::fixture::shell();
    #[cfg(unix)]
    std::path::Path::new("/bin/sh")
}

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

#[cfg(unix)]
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
    let command = if cfg!(windows) {
        "[IO.File]::AppendAllText((Join-Path $PWD 'only-once'),'approved'); [Console]::Write('the file is ready')"
    } else {
        "printf approved >> only-once; printf 'the file is ready'"
    };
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
        shell_call(if cfg!(windows) {
            "[Console]::Write('approved-on-final-step')"
        } else {
            "printf approved-on-final-step; :"
        }),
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
        shell_call(if cfg!(windows) {
            "[Console]::Write('confirmed-task-output')"
        } else {
            "printf confirmed-task-output; :"
        }),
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
    let command = if cfg!(windows) {
        "[IO.File]::AppendAllText((Join-Path $PWD 'marker'),'approved')"
    } else {
        "printf approved >> marker"
    };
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
    assert!(shell["html"].as_str().unwrap().contains(if cfg!(windows) {
        "中的命令 [IO.File]"
    } else {
        "中的命令 printf approved"
    }));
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

#[cfg(unix)]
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
                frame["event"] == "prompt"
                    && frame["html"]
                        .as_str()
                        .unwrap()
                        .contains(&format!("{}first", std::path::MAIN_SEPARATOR))
            })
            .await;
        let second = gui
            .find(|frame| {
                frame["event"] == "prompt"
                    && frame["html"]
                        .as_str()
                        .unwrap()
                        .contains(&format!("{}second", std::path::MAIN_SEPARATOR))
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
        action_summary: None,
        target: Target {
            name: "inspect",
            title: None,
            description: "Mock browser reader",
            arguments: &args,
            site: Some("example.test"),
            page: Some("https://example.test/a"),
            page_context: None,
            read_only: true,
            destructive: false,
            open_world: true,
            resource: None,
        },
    };
    let Approval::Pending(mut site) = time::timeout(
        Duration::from_secs(2),
        Owner::approve(&*owners, &run, &request),
    )
    .await
    .unwrap() else {
        panic!("tool must return pending")
    };
    let card = gui.event("prompt").await;
    let hint = card["hint"].as_str().unwrap();
    assert!(!hint.is_empty() && !hint.contains("回复这条消息：拒绝"));
    let restored = gui.result("prompts", None).await;
    assert_eq!(restored["prompts"][0]["hint"], hint);
    assert!(matches!(
        site.decision.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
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
                tab_hold: None,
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
        action_summary: None,
        target: cortana_mcp::Target {
            name: "browser_click",
            title: None,
            description: "",
            arguments: args,
            site: Some("example.test:8443"),
            page: Some("https://example.test:8443/home"),
            page_context: None,
            read_only: false,
            destructive: false,
            open_world: true,
            resource: None,
        },
    }
}

#[tokio::test]
async fn desktop_browser_uses_owner_intent_for_form_steps_and_asks_before_broader_access() {
    let temp = Temp::new();
    let server = temp.0.join("browser-fixture.sh");
    fs::write(&server, r#"
export PATH=/usr/bin:$PATH
reply() { printf '{"jsonrpc":"2.0","id":%s,%s}\n' "$id" "$1"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"server/discover"'*)
      reply '"error":{"code":-32601,"message":"Method not found"}' ;;
    *'"method":"initialize"'*)
      reply '"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"browser-fixture","version":"1"}}' ;;
    *'"method":"tools/list"'*)
      reply '"result":{"tools":[{"name":"browser_snapshot","inputSchema":{"type":"object"}},{"name":"browser_navigate","inputSchema":{"type":"object"}},{"name":"browser_fill_form","inputSchema":{"type":"object"}},{"name":"browser_click","inputSchema":{"type":"object"}},{"name":"browser_evaluate","inputSchema":{"type":"object"}}]}' ;;
    *'"method":"tools/call"'*)
      case "$line" in
        *'"name":"browser_navigate"'*) output='### Open tabs\n- 0: (current) [Fixture](https://example.test/project/members)' ;;
        *'"name":"browser_snapshot"'*) output='### Snapshot\n- form \"Project\" [ref=e1]:\n  - button \"Expand details\" [ref=e2]\n  - textbox \"Work email\" [ref=e3]\n  - combobox \"Role\" [ref=e4]\n  - button \"Save\" [ref=e5]\n  - button \"Make admin\" [ref=e6]' ;;
        *'"name":"browser_fill_form"'*) output='Filled form' ;;
        *'"element":"Save"'*) output='Granted viewer' ;;
        *'"element":"Make admin"'*) output='Granted admin' ;;
        *'"name":"browser_click"'*) output='Expanded details' ;;
        *'"name":"browser_evaluate"'*) output='Project members' ;;
      esac
      reply "\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"$output\"}]}" ;;
  esac
done
"#).unwrap();
    fs::write(
        temp.0.join("config.toml"),
        format!(
            "[model]\nname = 'scripted'\n[sleep]\nidle_minutes = 0\n[mcp.servers.edge]\ncommand = {}\nargs = [{}]\nsites = true\n",
            json!(fixture_shell()), json!(server),
        ),
    ).unwrap();

    let resume_after_access = Arc::new(Notify::new());
    let resume_after_escalation = Arc::new(Notify::new());
    let action = |id: &str, name: &str, args: Value| ToolCall {
        id: id.into(),
        ..call(
            "mcp_call",
            json!({"name":format!("edge__{name}"),"arguments":args}),
        )
    };
    let request = "给同事 lin@example.test 开通项目只读权限。";
    let form = json!({"fields":[
        {"name":"Work email","target":"e3","value":"lin@example.test"},
        {"name":"Role","target":"e4","value":"Viewer"}
    ]});
    let conversation = Script::new([
        Step::Calls(vec![action(
            "navigate",
            "browser_navigate",
            json!({"url":"https://example.test/project/members"}),
        )]),
        Step::Wait(
            resume_after_access.clone(),
            vec![action(
                "expand",
                "browser_click",
                json!({"element":"Expand details","target":"e2"}),
            )],
        ),
        Step::Calls(vec![action(
            "read-title",
            "browser_evaluate",
            json!({"function":"() => document.title"}),
        )]),
        Step::Calls(vec![action("fill", "browser_fill_form", form.clone())]),
        Step::Calls(vec![action(
            "save",
            "browser_click",
            json!({"element":"Save","target":"e5"}),
        )]),
        Step::Calls(vec![action(
            "escalate",
            "browser_click",
            json!({"element":"Make admin","target":"e6"}),
        )]),
        Step::Wait(resume_after_escalation.clone(), vec![]),
    ]);
    let (mut gui, _) = Gui::start(&temp, conversation, false).await;
    let fast = Script::new([
        Step::Reply("allow"),
        Step::Reply("allow"),
        Step::Reply("allow"),
        Step::Reply("ask"),
        Step::Reply("ask"),
    ]);
    let review = Script::new([
        Step::Reply(r#"{"decision":"allow","reason":"保存指定账号的只读权限"}"#),
        Step::Reply(
            r#"{"decision":"ask","reason":"管理员权限超出了你要求的只读范围","element":"设为管理员按钮","purpose":"提升成员权限","consequence":"该成员将获得管理项目的权限"}"#,
        ),
    ]);
    gui.server.outbox.0.set_browser_judge(AutoJudge::TwoStage {
        fast: fast.clone(),
        review: review.clone(),
    });

    gui.send("browser-turn", request).await;
    let site = gui.event("prompt").await;
    let site_html = site["html"].as_str().unwrap();
    assert!(
        site_html.starts_with("<b>网站访问请求</b>\n网站：example.test\n"),
        "{site_html}"
    );
    assert!(
        site_html.contains("目标地址：https://example.test/project/members"),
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

    for (id, expected) in [
        ("expand", "Expanded details"),
        ("read-title", "Project members"),
        ("fill", "Filled form"),
        ("save", "Granted viewer"),
    ] {
        let finished = gui
            .find(|frame| frame["event"] == "tool_finished" && frame["call_id"] == id)
            .await;
        assert_eq!(finished["is_error"], false);
        assert_eq!(finished["output"], expected);
    }
    let escalation = gui.event("prompt").await;
    let html = escalation["html"].as_str().unwrap();
    assert!(
        html.starts_with("<b>网站敏感操作确认</b>\n网站：example.test\n"),
        "{html}"
    );
    assert!(!html.contains("MCP 工具请求"), "{html}");
    assert!(!html.contains("工具："), "{html}");
    assert!(!html.contains('⚠'), "{html}");
    assert!(
        html.contains("原因：管理员权限超出了你要求的只读范围"),
        "{html}"
    );
    assert!(
        html.contains("当前页面：https://example.test/project/members"),
        "{html}"
    );
    assert_eq!(
        escalation["buttons"],
        json!([[
            {"label":"允许","data":"allow"}, {"label":"拒绝","data":"deny"}
        ]])
    );
    assert!(html.contains("操作目标：设为管理员按钮"));
    assert!(html.contains("操作目的：提升成员权限"));
    assert!(html.contains("预计后果：该成员将获得管理项目的权限"));
    assert!(!html.contains("<pre>") && !html.contains("e6") && !html.contains("target"));
    let pending = gui
        .find(|frame| frame["event"] == "tool_finished" && frame["call_id"] == "escalate")
        .await;
    assert!(
        pending["output"]
            .as_str()
            .unwrap()
            .starts_with("Approval pending (")
    );
    gui.find(|frame| frame["event"] == "reasoning" && frame["step"] == 7)
        .await;
    answer(&mut gui, &escalation, "allow").await;
    wait_for_update(&gui, DESKTOP_TAPE).await;
    resume_after_escalation.notify_one();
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
            ("browser_fill_form", "site_topic", false),
            ("browser_click", "site_topic", false),
            ("browser_click", "owner", false),
        ]
    );
    assert_eq!(fast.requests.lock().unwrap().len(), 5);
    {
        let reviews = review.requests.lock().unwrap();
        assert_eq!(reviews.len(), 2);
        let Message::User(payload) = &reviews[0].messages[0] else {
            panic!("missing form submission context");
        };
        let data: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(data["owner_messages"], json!([request]));
        assert_eq!(data["page"], "https://example.test/project/members");
        assert_eq!(data["arguments"]["element"], "Save");
        let fill = data["recent_actions"].as_array().unwrap().last().unwrap();
        assert_eq!(fill["arguments"]["arguments"], form);
        assert!(!payload.contains("Filled form"));
        assert_eq!(
            data["untrusted_page_context"]["elements"][0]["name"],
            "Save"
        );
        assert!(!data["owner_messages"].to_string().contains("Make admin"));
    }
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
    assert_eq!(
        Owner::tab_thread(&*owners, &topic_run).as_deref(),
        Some("desktop~t2")
    );
    assert_eq!(Owner::tab_thread(&*owners, &task_run), None);
    for run in [&topic_run, &task_run] {
        // Different arguments from the explicit ask keep this a distinct approval.
        let args = json!({"element":"open"});
        let request = mcp_site_request(&args);
        let Approval::Pending(pending) = Owner::approve(&*owners, run, &request).await else {
            panic!("expected a pending site approval")
        };
        let card = gui.event("prompt").await;
        assert!(card.to_string().contains(
            "允许：在当前上下文或该后台任务内访问 example.test:8443 及其子域名。为完成你的明确要求，可直接填写并提交必要信息。超出范围、涉及凭据或上传本地文件时仍会询问。"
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

fn tabs_fixture(temp: &Temp) -> (std::path::PathBuf, std::path::PathBuf) {
    let server = temp.0.join("tabs-fixture.sh");
    let calls_log = temp.0.join("calls.log");
    let state_file = temp.0.join("tab-url.txt");
    let release_file = temp.0.join("release-navigate");
    fs::write(
            &server,
            format!(
                r####"
export PATH=/usr/bin:$PATH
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
                "[model]\nname = 'scripted'\n[sleep]\nidle_minutes = 0\n[mcp.servers.edge]\ncommand = {}\nargs = [{}]\nsites = true\n",
                json!(fixture_shell()), json!(server),
            ),
        )
        .unwrap();

    (calls_log, release_file)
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
        let (calls_log, release_file) = tabs_fixture(&temp);
        if !matches!(scenario, Scenario::DropBeforeDelivery) {
            fs::write(&release_file, "").unwrap();
        }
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

// Let the task start, but hold its first model step until the owner's
// follow-up has been recorded in the same desktop conversation.
#[cfg(unix)]
struct ClaudeTask {
    cwd: std::path::PathBuf,
    release: Arc<Notify>,
}

#[cfg(unix)]
#[async_trait]
impl Model for ClaudeTask {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let mut message = AssistantMessage::default();
        match request.messages.last().unwrap() {
            Message::User(text) if text.starts_with("[Scheduled task #") => {
                self.release.notified().await;
                message.tool_calls.push(call(
                    "claude_code",
                    json!({"cwd":self.cwd,"prompt":"在指定目录离线开发","title":"本地开发"}),
                ));
            }
            Message::User(text) if text.contains("审批申请") => {
                message
                    .tool_calls
                    .push(call("task_create", json!({"prompt":"EXCLUDE_TASK_PROMPT"})));
            }
            Message::Tool(result) => {
                assert!(!result.is_error, "{result:?}");
                message.content = "完成".into();
            }
            _ => message.content = "收到".into(),
        }
        Ok(LlmResponse {
            message,
            ..Default::default()
        })
    }
}

#[cfg(unix)]
const CLAUDE_GOAL: &str =
    "请在 platform-api 离线开发，可以读取和修改 apps/models/models.py，不要联网。";

#[cfg(unix)]
fn claude_models_edit(temp: &Temp) -> Value {
    let file = temp.0.join("platform-api/apps/models/models.py");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, "size = 1\n").unwrap();
    json!({"file_path":file,"old_string":"size = 1","new_string":"size = 2"})
}

#[cfg(unix)]
async fn start_claude_task(
    temp: &Temp,
    permissions: &[(&str, Value)],
    approval: crate::config::ClaudeCodeApproval,
    fast: Arc<Script>,
    review: Arc<Script>,
) -> Gui {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let cwd = temp.0.join("scratch");
    fs::create_dir(&cwd).unwrap();
    let cli = temp.0.join("fake-claude");
    let mut script = String::from(
        r#"#!/bin/sh
set -eu
IFS= read -r init
IFS= read -r prompt
printf '%s\n' '{"type":"system","subtype":"init","session_id":"screening-test"}'
"#,
    );
    for (index, (name, input)) in permissions.iter().enumerate() {
        let request = json!({"type":"control_request","request_id":index.to_string(),"request":{
            "subtype":"can_use_tool","tool_name":name,"tool_use_id":format!("tool-{index}"),
            "description":"EXCLUDE_DESCRIPTION","input":input,
            "permission_suggestions":[{"type":"addDirectories","directories":[temp.0]}]
        }});
        script.push_str(&format!("printf '%s\\n' '{}'\nIFS= read -r response\nprintf '%s\\n' \"$response\" >> replies.jsonl\n",
            request.to_string().replace('\'',"'\\''")));
    }
    script.push_str(r#"printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"session_id":"screening-test","result":"done"}'
"#);
    fs::write(&cli, script).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        temp.0.join("config.toml"),
        format!(
            "[model]\nname='scripted'\n[sleep]\nidle_minutes=0\n[claude_code]\ncommand={}\n",
            json!(cli)
        ),
    )
    .unwrap();
    let release = Arc::new(Notify::new());
    let (mut gui, _) = Gui::start(
        temp,
        Arc::new(ClaudeTask {
            cwd,
            release: release.clone(),
        }),
        false,
    )
    .await;
    gui.server
        .outbox
        .0
        .set_claude_code_policy(crate::policy::ClaudeCodePolicy {
            local: crate::test_support::local_policy(&temp.0),
            shell_rules: Default::default(),
            approval,
            shell_mode: crate::policy::ApprovalMode::Auto,
            judge: Some(AutoJudge::TwoStage { fast, review }),
        });
    for (id, text) in [
        ("goal", CLAUDE_GOAL),
        ("delegate", "Claude Code 的审批申请，你应该先处理……"),
        ("follow", "查得怎么样了？"),
    ] {
        gui.send(id, text).await;
        let turn = gui
            .find(|f| f["event"] == "turn_finished" && f["turn"] == id)
            .await;
        assert!(turn["error"].is_null(), "{turn}");
        if id == "delegate" {
            gui.event("task_started").await;
        }
    }
    release.notify_one();
    gui
}

#[cfg(unix)]
async fn claude_replies(mut gui: Gui, temp: &Temp, automatic: bool) -> Vec<Value> {
    let end = gui.event("task_finished").await;
    assert_eq!(end["outcome"], "completed", "{end}");
    for frame in &gui.saved {
        assert_ne!(frame["event"], "prompt", "unexpected owner prompt {frame}");
        if automatic {
            assert_ne!(frame["waiting_approval"], true, "{frame}");
            assert!(!frame.to_string().contains(r#""status":"waiting_approval""#));
        }
    }
    gui.close().await;
    fs::read_to_string(temp.0.join("scratch/replies.jsonl"))
        .unwrap()
        .lines()
        .enumerate()
        .map(|(i, line)| {
            let event: Value = serde_json::from_str(line).unwrap();
            assert_eq!(event["type"], "control_response");
            assert_eq!(event["response"]["request_id"], i.to_string());
            assert_eq!(event["response"]["subtype"], "success");
            let response = event["response"]["response"].clone();
            assert!(response.get("updatedPermissions").is_none());
            response
        })
        .collect()
}

fn claude_question(text: &str) -> Value {
    json!({"header":"选择","question":text,"options":[
        {"label":"离线","description":"只用本地资源"},
        {"label":"联网","description":"访问外部服务"}
    ]})
}

fn claude_payload(request: &LlmRequest) -> Value {
    let [Message::User(text)] = request.messages.as_slice() else {
        panic!()
    };
    assert!(!text.contains("EXCLUDE"), "{text}");
    serde_json::from_str(text).unwrap()
}

#[cfg(unix)]
#[tokio::test]
async fn claude_auto_task_handles_permissions_plans_and_questions_without_cards_or_waits() {
    let temp = Temp::new();
    fs::create_dir_all(temp.0.join("memory")).unwrap();
    fs::write(
        temp.0.join("memory/MEMORY.md"),
        "偏好离线和中文。sk-EXCLUDE",
    )
    .unwrap();
    fs::write(temp.0.join("memory/SHORT-TERM.md"), "当前只处理模型文件。").unwrap();
    let edit = claude_models_edit(&temp);
    let fast = Script::new([
        Step::Reply("allow"),
        Step::Reply("review"),
        Step::Reply("allow"),
        Step::Fail,
    ]);
    let review = Script::new([
        Step::Reply(r#"{"decision":"deny","reason":"你要求离线开发，禁止联网"}"#),
        Step::Reply(r#"{"decision":"deny","reason":"请去掉发布步骤。"}"#),
        Step::Reply(r#"{"decision":"allow","reason":"符合离线开发要求。"}"#),
        Step::Fail,
        Step::Reply(r#"{"decision":"ask","reason":"无效裁决"}"#),
        Step::Reply(r#"{"decision":"answer","answer":"离线","reason":"遵照主人要求"}"#),
        Step::Reply(r#"{"decision":"answer","answer":"离线, 中文","reason":"沿用偏好"}"#),
    ]);
    let mut multiple = claude_question("有哪些偏好？");
    multiple["multiSelect"] = json!(true);
    multiple["options"][1]["label"] = json!("中文");
    let actions = [
        ("Read", json!({"file_path":edit["file_path"]})),
        (
            "WebFetch",
            json!({"url":"https://example.test/docs?a=1&token=EXCLUDE"}),
        ),
        ("Edit", edit),
        ("ExitPlanMode", json!({"plan":"修改并发布"})),
        ("ExitPlanMode", json!({"plan":"只修改和测试"})),
        ("Bash", json!({"command":"sudo true"})),
        ("Bash", json!({"command":"cargo test"})),
        ("ExitPlanMode", json!({"plan":"其他计划"})),
        (
            "AskUserQuestion",
            json!({"questions":[claude_question("开发环境？"),multiple]}),
        ),
    ];
    let gui = start_claude_task(
        &temp,
        &actions,
        crate::config::ClaudeCodeApproval::Auto,
        fast.clone(),
        review.clone(),
    )
    .await;
    let replies = claude_replies(gui, &temp, true).await;
    assert_eq!(replies.len(), actions.len());
    for i in [0, 2, 4] {
        assert_eq!(
            replies[i],
            json!({"behavior":"allow","updatedInput":actions[i].1})
        );
    }
    for i in [1, 3, 5, 6, 7] {
        assert_eq!(replies[i]["behavior"], "deny");
        assert!(
            replies[i]["message"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
    }
    assert_eq!(replies[3]["message"], "请去掉发布步骤。");
    assert_eq!(
        replies[8]["updatedInput"]["answers"],
        json!({"开发环境？":"离线","有哪些偏好？":"离线, 中文"})
    );
    let fast = fast.requests.lock().unwrap();
    let review = review.requests.lock().unwrap();
    assert_eq!((fast.len(), review.len()), (4, 7));
    for request in fast.iter().chain(&*review) {
        let data = claude_payload(request);
        assert_eq!(
            data["owner_messages"],
            json!([CLAUDE_GOAL, "Claude Code 的审批申请，你应该先处理……"])
        );
        assert_eq!(data["later_owner_messages"], json!(["查得怎么样了？"]));
        assert_eq!(data["claude_prompt_excerpt"], "在指定目录离线开发");
        assert_eq!(data["session_title"], "本地开发");
        if data["question"].is_object() {
            let memory = data["owner_memory"].as_str().unwrap();
            assert!(memory.contains("偏好离线和中文") && memory.contains("当前只处理模型文件"));
            assert!(data.get("standing_authorizations").is_none());
            assert_eq!(
                data["question"]["options"][0]["description"],
                "只用本地资源"
            );
        } else {
            let standing = data["standing_authorizations"].as_str().unwrap();
            assert!(standing.contains("偏好离线和中文") && standing.contains("当前只处理模型文件"));
            assert!(data.get("owner_memory").is_none());
        }
    }
    assert_eq!(claude_payload(&review[6])["question"]["multi_select"], true);
    assert_eq!(
        claude_payload(&review[0])["input"]["url"],
        "https://example.test/docs?a=1&token=[REDACTED]"
    );
    assert_eq!(claude_payload(&fast[2])["active_denials"], json!([]));
}

#[cfg(unix)]
#[tokio::test]
async fn claude_auto_forwards_only_unresolved_questions_to_the_owner() {
    let temp = Temp::new();
    let fast = Script::new([]);
    let review = Script::new([
        Step::Reply(r#"{"decision":"answer","answer":"离线","reason":"主人已指定"}"#),
        Step::Reply(r#"{"decision":"ask_owner","reason":"偏好未知"}"#),
        Step::Fail,
        Step::Reply("not json"),
        Step::Reply(r#"{"decision":"answer","answer":" "}"#),
    ]);
    let questions = ["明确", "要决定", "出错", "无效", "空白"].map(claude_question);
    let mut gui = start_claude_task(
        &temp,
        &[("AskUserQuestion", json!({"questions":questions}))],
        crate::config::ClaudeCodeApproval::Auto,
        fast.clone(),
        review.clone(),
    )
    .await;
    for text in ["要决定", "出错", "无效", "空白"] {
        let prompt = gui.event("prompt").await;
        assert_eq!(prompt["source"], json!({"task":1}));
        assert!(prompt["html"].as_str().unwrap().contains(text), "{prompt}");
        assert_eq!(
            gui.result("tasks", None).await["tasks"][0]["active_run"]["waiting_approval"],
            true
        );
        answer(&mut gui, &prompt, "option-0").await;
    }
    let replies = claude_replies(gui, &temp, false).await;
    assert_eq!(
        replies[0]["updatedInput"]["answers"]
            .as_object()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(review.requests.lock().unwrap().len(), 5);
    assert!(fast.requests.lock().unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn claude_manual_sends_every_request_directly_and_restricts_hard_limits_to_once() {
    let temp = Temp::new();
    let fast = Script::new([]);
    let review = Script::new([]);
    let actions = [
        ("Bash", json!({"command":"sudo true"})),
        ("Read", json!({"file_path":".env"})),
        ("ExitPlanMode", json!({"plan":"修改并测试"})),
        ("Edit", claude_models_edit(&temp)),
        (
            "AskUserQuestion",
            json!({"questions":[claude_question("开发环境？")]}),
        ),
    ];
    let mut gui = start_claude_task(
        &temp,
        &actions,
        crate::config::ClaudeCodeApproval::Ask,
        fast.clone(),
        review.clone(),
    )
    .await;
    for (i, button) in ["deny", "deny", "allow", "deny", "option-0"]
        .iter()
        .enumerate()
    {
        let prompt = gui.event("prompt").await;
        assert_eq!(prompt["source"], json!({"task":1}));
        let html = prompt["html"].as_str().unwrap();
        assert!(
            html.contains(["提权", "敏感凭据", "修改并测试", "models.py", "开发环境？"][i]),
            "{html}"
        );
        assert_eq!(
            prompt["buttons"].to_string().contains("always"),
            matches!(i, 2 | 3)
        );
        if i == 4 {
            let origin = gui.server.app.agent.tape(DESKTOP_TAPE);
            assert!(origin.entries().await.unwrap().iter().any(|entry| matches!(
                &entry.kind, EntryKind::Event { name, data }
                    if name == "claude_code_denial" && data["by_owner"] == true && data["tool"] == "Edit"
            )));
        }
        answer(&mut gui, &prompt, button).await;
    }
    let replies = claude_replies(gui, &temp, false).await;
    assert_eq!(replies[4]["updatedInput"]["answers"]["开发环境？"], "离线");
    assert!(fast.requests.lock().unwrap().is_empty() && review.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn claude_questions_isolate_memory_and_discard_revoked_answers() {
    use cortana_claude_code::OwnerWait;
    let temp = Temp::new();
    let (gui, _) = Gui::start(&temp, Script::new([]), false).await;
    let app = &gui.server.app;
    fs::write(
        temp.0.join("memory/MEMORY.md"),
        format!("PRIVATE sk-EXCLUDE\n{}", "x".repeat(10000)),
    )
    .unwrap();
    let owners = &gui.server.outbox.0;
    let release = Arc::new(Notify::new());
    const ANSWER: &str = r#"{"decision":"answer","answer":"离线","reason":"已知要求"}"#;
    let review = Script::new(
        (0..5)
            .map(|_| Step::Reply(ANSWER))
            .chain([Step::Stream(release.clone(), ANSWER)]),
    );
    owners.set_claude_code_policy(crate::policy::ClaudeCodePolicy {
        local: crate::test_support::local_policy(&temp.0),
        shell_rules: Default::default(),
        approval: crate::config::ClaudeCodeApproval::Auto,
        shell_mode: crate::policy::ApprovalMode::Auto,
        judge: Some(AutoJudge::Single(review.clone())),
    });
    let session = SessionInfo {
        id: "test".into(),
        title: "测试".into(),
        cwd: temp.0.clone(),
    };
    let question: Question = serde_json::from_value(claude_question("环境？")).unwrap();
    let context = |space: &str| ToolContext {
        run: RunContext {
            tape: app.agent.tape(space),
            run_id: "test".into(),
            state: Arc::default(),
            step: 1,
        },
        call: call("claude_code", json!({"prompt":"离线处理"})),
    };
    for (i, space) in ["desktop", "cli", "owner", "telegram:123", "telegram:-456"]
        .into_iter()
        .enumerate()
    {
        let ctx = context(space);
        ctx.run
            .tape
            .append(
                EntryKind::Message(Message::User("离线".into())),
                Value::Null,
            )
            .await
            .unwrap();
        assert_eq!(
            owners
                .answer(&ctx, &session, &question, &mut OwnerWait::default())
                .await
                .as_deref(),
            Some("离线")
        );
        let data = claude_payload(&review.requests.lock().unwrap()[i]);
        let memory = data["owner_memory"].as_str().unwrap_or_default();
        assert_eq!(memory.contains("PRIVATE"), i < 3);
        assert!(memory.len() <= 8192);
        if i >= 3 {
            assert!(data.get("owner_memory").is_none());
        }
        assert!(data.get("standing_authorizations").is_none());
    }
    let ctx = context("telegram:123");
    let ask = || async {
        owners
            .answer(&ctx, &session, &question, &mut OwnerWait::default())
            .await
    };
    let (reply, ()) = tokio::join!(ask(), async {
        time::timeout(Duration::from_secs(3), async {
            while review.requests.lock().unwrap().len() < 6 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        app.hub.cancel_conversation(app, "telegram:123").await;
        release.notify_one();
    });
    assert_eq!(reply, None);
    assert_eq!(ask().await, None);
    assert_eq!(review.requests.lock().unwrap().len(), 6);
    gui.close().await;
}

#[tokio::test]
async fn claude_review_revoked_channel_discards_allow_and_rejects_subsequent_requests() {
    use cortana_claude_code::{Approval, OwnerWait, Permission};
    let temp = Temp::new();
    let (gui, _) = Gui::start(&temp, Script::new([]), false).await;
    let release = Arc::new(Notify::new());
    let fast = Script::new([Step::Stream(release.clone(), "allow")]);
    let owners = &gui.server.outbox.0;
    owners.set_claude_code_policy(crate::policy::ClaudeCodePolicy {
        local: crate::test_support::local_policy(&temp.0),
        shell_rules: Default::default(),
        approval: crate::config::ClaudeCodeApproval::Auto,
        shell_mode: crate::policy::ApprovalMode::Auto,
        judge: Some(AutoJudge::TwoStage {
            fast: fast.clone(),
            review: Script::new([]),
        }),
    });
    let channel = "telegram:123";
    let app = &gui.server.app;
    let tape = app.agent.tape(channel);
    tape.append(
        EntryKind::Message(Message::User("查看 src".into())),
        Value::Null,
    )
    .await
    .unwrap();
    let ctx = ToolContext {
        run: RunContext {
            tape,
            run_id: "test".into(),
            state: Arc::default(),
            step: 1,
        },
        call: call("claude_code", json!({})),
    };
    let session = SessionInfo {
        id: "fake".into(),
        title: "fake".into(),
        cwd: temp.0.clone(),
    };
    let p = Permission {
        tool: "Read".into(),
        input: json!({"file_path":"../src"}),
        blocked_path: None,
        description: None,
        can_always: false,
    };
    let approve = || async {
        owners
            .approve(&ctx, &session, &p, &mut OwnerWait::default())
            .await
    };
    let (decision, ()) = tokio::join!(approve(), async {
        time::timeout(Duration::from_secs(3), async {
            while fast.requests.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        app.hub.cancel_conversation(app, channel).await;
        release.notify_one();
    });
    assert_eq!(
        decision,
        Approval::Deny(Some(crate::policy::REVOKED.into()))
    );
    assert_eq!(approve().await, decision);
    assert_eq!(fast.requests.lock().unwrap().len(), 1);
    gui.close().await;
}

#[tokio::test]
async fn browser_receipts_arriving_on_the_final_step_keep_tabs_across_the_batch() {
    let temp = Temp::new();
    let (log, release) = tabs_fixture(&temp);
    fs::write(release, "").unwrap();
    let before_finish = Arc::new(Notify::new());
    let follow_up = Arc::new(Notify::new());
    let action = |id: &str, name: &str, arguments: Value| ToolCall {
        id: id.into(),
        ..call(
            "mcp_call",
            json!({"name":format!("edge__{name}"),"arguments":arguments}),
        )
    };
    let script = Script::new([
        Step::Calls(vec![action(
            "open",
            "browser_tabs",
            json!({"action":"new"}),
        )]),
        Step::Calls(
            ["144", "146", "147"]
                .map(|id| {
                    action(
                        id,
                        "browser_navigate",
                        json!({"url":format!("https://example.test/task/{id}")}),
                    )
                })
                .to_vec(),
        ),
        Step::Stream(before_finish.clone(), "正在等待确认"),
        Step::Stream(follow_up.clone(), "继续完成"),
    ]);
    let (mut gui, _) = Gui::start(&temp, script.clone(), false).await;
    let app = gui.server.app.clone();
    app.approvals
        .batch_window(Duration::from_secs(10), Duration::from_secs(20));
    gui.send("last-step", "检查页面").await;
    let cards = [
        gui.event("prompt").await,
        gui.event("prompt").await,
        gui.event("prompt").await,
    ];
    gui.find(|frame| frame["event"] == "text" && frame["delta"] == "正在等待确认")
        .await;
    for card in &cards[..2] {
        answer(&mut gui, card, "session").await;
    }
    time::timeout(Duration::from_secs(3), async {
        while app.approvals.queued_updates(DESKTOP_TAPE) != 2 {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    before_finish.notify_one();
    assert_eq!(gui.event("turn_finished").await["turn"], "last-step");
    wait_for_buffer(&gui, 2).await;
    assert!(!fs::read_to_string(&log).unwrap().contains("close:"));
    answer(&mut gui, &cards[2], "session").await;
    gui.find(|frame| frame["event"] == "text" && frame["delta"] == "继续完成")
        .await;
    assert!(!fs::read_to_string(&log).unwrap().contains("close:"));
    assert_eq!(
        update(&script.requests.lock().unwrap()[3].messages)
            .matches("[Approval update: ")
            .count(),
        3
    );
    follow_up.notify_one();
    gui.event("turn_finished").await;
    time::timeout(Duration::from_secs(3), async {
        while !fs::read_to_string(&log).unwrap().contains("close:1") {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    gui.close().await;
    let calls = fs::read_to_string(log).unwrap();
    assert_eq!(calls.matches("close:").count(), 1, "{calls}");
}

#[cfg(unix)]
#[tokio::test]
async fn shell_and_browser_review_share_verified_task_history_and_private_standing_grants() {
    use cortana_mcp::{Owner, SiteActionReview, Target};
    use cortana_shell::{ApprovalRequest, Approver, Authorization};

    let temp = Temp::new();
    let (gui, _) = Gui::start(&temp, Script::new([]), false).await;
    let app = &gui.server.app;
    fs::write(temp.0.join("memory/MEMORY.md"), format!(
        "仅限离\u{200b}线维护 token=EXCLUDE_VALUE\n[EXCLUDE_EXTERNAL](/memories/knowledge/external.md)\n{}", "测".repeat(9000)
    )).unwrap();
    let owners = &gui.server.outbox.0;
    let fast = Script::new((0..6).map(|_| Step::Reply("ask")));
    let review =
        Script::new((0..6).map(|_| Step::Reply(r#"{"decision":"allow","reason":"本地检查"}"#)));
    let judge = AutoJudge::TwoStage {
        fast: fast.clone(),
        review: review.clone(),
    };
    owners.set_browser_judge(judge.clone());
    let authorizer = crate::shell_prompts::ShellAuthorizer {
        owners: owners.clone(),
        policy: ShellPolicy {
            local: crate::test_support::local_policy(&temp.0),
            mode: ApprovalMode::Auto,
            rules: Default::default(),
            judge: Some(judge),
            rg_configured: false,
        },
    };
    let request = ApprovalRequest {
        command: "python3 -c 'print(1)'",
        cwd: &temp.0,
        timeout: Duration::from_secs(10),
    };
    let target = Target {
        name: "browser_navigate",
        title: None,
        description: "",
        site: Some("example.test"),
        page: None,
        page_context: None,
        arguments: &Value::Null,
        read_only: false,
        destructive: false,
        open_world: true,
        resource: None,
    };
    let source = app.agent.tape("desktop");
    for (run_id, text) in [("first", "检查项目"), ("create", "只读")] {
        source
            .append(
                EntryKind::Message(Message::User(text.into())),
                json!({"run_id":run_id}),
            )
            .await
            .unwrap();
    }
    let create = call("task_create", json!({"prompt":"EXCLUDE_GENERATED"}));
    source
        .append(
            EntryKind::Message(Message::Assistant(AssistantMessage {
                tool_calls: vec![create.clone()],
                ..Default::default()
            })),
            json!({"run_id":"create"}),
        )
        .await
        .unwrap();
    source
        .append(
            EntryKind::Message(Message::Tool(cortana_core::ToolResult {
                call_id: create.id,
                name: create.name,
                content: json!({"id":42}).to_string(),
                is_error: false,
                images: vec![],
            })),
            json!({"run_id":"create"}),
        )
        .await
        .unwrap();
    source
        .handoff("compact", json!({"v":2,"coverage":{"tail_from_id":null}}))
        .await
        .unwrap();
    source
        .append(
            EntryKind::Message(Message::User("先别修改".into())),
            json!({"run_id":"later"}),
        )
        .await
        .unwrap();

    let mut ctx = ToolContext {
        run: RunContext {
            tape: app.agent.tape("task-42"),
            run_id: "task".into(),
            step: 1,
            state: Arc::new(serde_json::Map::from_iter([
                (cortana_live::ORIGIN.into(), json!("desktop")),
                (cortana_live::THREAD.into(), json!("desktop")),
                (cortana_live::TASK_ID.into(), json!(42)),
            ])),
        },
        call: call("shell", json!({})),
    };
    ctx.run
        .tape
        .append(
            EntryKind::Message(Message::User("EXCLUDE_RECEIPT".into())),
            json!({"source":"approval","owner_note":"停止写入"}),
        )
        .await
        .unwrap();
    for space in ["desktop", "owner", "isolated"] {
        Arc::make_mut(&mut ctx.run.state).insert(crate::app::SPACE_STATE_KEY.into(), json!(space));
        assert!(matches!(
            authorizer.authorize(&ctx, &request).await,
            Authorization::Allow { .. }
        ));
        assert_eq!(
            owners.review_site_action(&ctx, "browser", &target).await,
            SiteActionReview::Allow
        );
    }
    {
        let fast = fast.requests.lock().unwrap();
        let review = review.requests.lock().unwrap();
        assert_eq!((fast.len(), review.len()), (6, 6));
        for (i, (initial, reviewed)) in fast.iter().zip(review.iter()).enumerate() {
            assert_eq!(initial.messages, reviewed.messages[..1]);
            let data = claude_payload(initial);
            assert_eq!(data["owner_messages"], json!(["检查项目", "只读"]));
            assert_eq!(
                data["later_owner_messages"],
                json!(["先别修改", "停止写入"])
            );
            if i < 4 {
                let memory = data["standing_authorizations"].as_str().unwrap();
                assert!(memory.contains("仅限离线维护") && memory.contains("[REDACTED]"));
                assert!(memory.chars().count() <= 8192);
            } else {
                assert!(data.get("standing_authorizations").is_none());
            }
        }
    }

    ctx.run.tape = source;
    ctx.run.state = Arc::default();
    let lark = Script::new([Step::Reply("ask")]);
    let target = crate::policy::LarkReplyTarget {
        chat_name: "测试组",
        chat_id: "group",
        chat_mode: "group",
        sender_name: "测试账号",
        sender_id: "sender",
        message_id: "message",
        incoming_message: "收到消息了吗？",
        prepend_identity: false,
        reply_text: "收到",
    };
    let _ = crate::policy::review_lark_reply(&AutoJudge::Single(lark.clone()), &ctx, &target).await;
    let data = claude_payload(&lark.requests.lock().unwrap()[0]);
    assert!(data.get("standing_authorizations").is_none());
    assert!(!data.to_string().contains("仅限离线维护"));
    ctx.run.state = Arc::new(serde_json::Map::from_iter([
        (
            cortana_live::ORIGIN.into(),
            json!(crate::owner_scope::BLOCKED_OWNER_DESTINATION),
        ),
        (crate::app::SPACE_STATE_KEY.into(), json!("owner")),
    ]));
    assert!(
        crate::policy::owner_context::standing_authorizations(owners, &ctx.run)
            .await
            .is_none()
    );
    gui.close().await;
}
