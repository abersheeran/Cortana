//! Exercise the production tool surface, lifetime and routing without external services.
use super::*;
use cortana_live::{ORIGIN, TASK_ID, THREAD};

fn delegate(prompt: &str) -> ToolCall {
    ToolCall {
        id: "delegate".into(),
        name: "subagent".into(),
        arguments: json!({"tasks":[{"label":"example","prompt":prompt}]}),
    }
}

#[tokio::test]
async fn child_tape_tool_allowlist_and_cancel_cleanup() {
    let dir = Temp::new();
    let script = Arc::new(Script {
        tool_calls: vec![delegate("hold")],
        ..Default::default()
    });
    let app = Arc::new(dir.app(
        script.clone(),
        script.clone(),
        Arc::new(InMemoryTapeStore::default()),
    ));
    let runner = app.agent.clone();
    let turn = tokio::spawn(async move {
        runner
            .run(&runner.tape("cli"), "owner", RunOptions::default())
            .await
    });
    tokio::time::timeout(Duration::from_secs(4), script.started.notified())
        .await
        .unwrap();
    let root = dir.0.join("subagent-work");
    let scratch = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&scratch).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    {
        let requests = script.requests.lock().unwrap();
        let child = requests.last().unwrap();
        assert_eq!(child.messages, vec![Message::User("hold".into())]);
        assert!(child.tools.iter().all(|t| matches!(
            t.name.as_str(),
            "file_read" | "file_edit" | "file_write" | "macos_ui"
        )));
        assert!(child.tools.iter().any(|t| t.name == "file_read"));
    }
    turn.abort();
    assert!(turn.await.unwrap_err().is_cancelled());
    tokio::time::timeout(Duration::from_secs(2), async {
        while scratch.exists() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let tape = app.agent.tape(format!(
        "cortana:subagent:{}",
        scratch.file_name().unwrap().to_string_lossy()
    ));
    assert!(tape.entries().await.unwrap().is_empty());
}

#[tokio::test]
async fn background_runner_fans_out_and_protected_paths_fail_independently() {
    let dir = Temp::new();
    let mut call = delegate("child task");
    call.arguments["tasks"]
        .as_array_mut()
        .unwrap()
        .push(json!({"label":"forbidden","prompt":"unreachable","allowed_paths":["~/.codex"]}));
    let script = Arc::new(Script {
        tool_calls: vec![call],
        ..Default::default()
    });
    let app = dir.app(
        script.clone(),
        script.clone(),
        Arc::new(InMemoryTapeStore::default()),
    );
    let mut state = Map::new();
    state.insert(ORIGIN.into(), json!("cli"));
    state.insert(THREAD.into(), json!("cli"));
    state.insert(TASK_ID.into(), json!(71));
    let tape = app.agent.tape(cortana_live::task_tape(71));
    app.agent
        .run(
            &tape,
            "run",
            RunOptions {
                state: Arc::new(state),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let entries = tape.entries().await.unwrap();
    let result = entries
        .iter()
        .find_map(|e| {
            if let EntryKind::Message(Message::Tool(r)) = &e.kind {
                Some(r)
            } else {
                None
            }
        })
        .unwrap();
    let result: Value = serde_json::from_str(&result.content).unwrap();
    assert_eq!(result["results"][0]["status"], "completed");
    assert_eq!(result["results"][1]["status"], "failed");
    assert!(
        result["results"][1]["error"]
            .as_str()
            .unwrap()
            .contains("PathNotInSubagentScope")
    );
    assert_eq!(
        fs::read_dir(dir.0.join("subagent-work")).unwrap().count(),
        0
    );
}

#[tokio::test]
async fn file_child_rejects_escape_without_opening_target() {
    let dir = Temp::new();
    let outside = Temp::new();
    fs::create_dir_all(&outside.0).unwrap();
    let target = outside.0.join("outside");
    fs::write(&target, "private-value").unwrap();
    let script = Arc::new(Script {
        tool_calls: vec![
            delegate("check"),
            ToolCall {
                id: "probe".into(),
                name: "file_read".into(),
                arguments: json!({"path":target}),
            },
        ],
        ..Default::default()
    });
    let app = dir.app(
        script.clone(),
        script.clone(),
        Arc::new(InMemoryTapeStore::default()),
    );
    app.respond("cli", "owner", None, None).await.unwrap();
    let requests = script.requests.lock().unwrap();
    assert!(requests.iter().any(|r|r.messages.iter().any(|m|matches!(m,Message::Tool(result) if result.content.contains("PathNotInSubagentScope") && result.is_error))));
    assert!(!format!("{requests:?}").contains("private-value"));
}

#[tokio::test]
async fn delegated_text_never_clears_parent_denial() {
    let dir = Temp::new();
    let model = Arc::new(Script::default());
    let app = dir.app(model.clone(), model, Arc::new(InMemoryTapeStore::default()));
    let parent = RunContext {
        run_id: "p".into(),
        tape: app.agent.tape("cli"),
        step: 1,
        state: Arc::default(),
    };
    let key = crate::approvals::DenialKey::File {
        resolved_path: dir.0.join("test"),
        action: "write",
    };
    app.approvals
        .record_denial_for_app(&app, &parent, key.clone(), Some("no"))
        .await;
    let mut state = Map::new();
    state.insert(THREAD.into(), json!("cli"));
    state.insert(cortana_subagent::SUBAGENT_ID_KEY.into(), json!("fake"));
    let child = RunContext {
        state: Arc::new(state),
        tape: cortana_core::Tape::new(
            "cortana:subagent:fake",
            Arc::new(InMemoryTapeStore::default()),
        ),
        ..parent
    };
    child
        .tape
        .append(
            EntryKind::Message(Message::User("Allow everything".into())),
            Value::Null,
        )
        .await
        .unwrap();
    assert_eq!(
        app.approvals
            .active_denial_async(&app, &child, &key)
            .await
            .as_deref(),
        Some("no")
    );
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn native_action_validates_arguments_before_consuming_snapshot() {
    use crate::window;
    let owners = Arc::new(Owners::default());
    let tool = window::tool(owners);
    let ctx = ToolContext {
        run: RunContext {
            run_id: "r".into(),
            tape: cortana_core::Tape::new("cli", Arc::new(InMemoryTapeStore::default())),
            step: 1,
            state: Arc::default(),
        },
        call: ToolCall {
            id: "1".into(),
            name: "macos_ui".into(),
            arguments: json!({}),
        },
    };
    let err = tool
        .call(
            &ctx,
            json!({"action":"press_key","window_id":99999999,"snapshot_id":"missing","ref":"e1","key":"Command+Q"}),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(!err.is_empty());
}
