//! Offline dispatch tests exercise real foreground and scheduler runs through App.
use super::*;
use crate::code_agents::CodeAgentId::{ClaudeCode as Claude, Codex as CodexId};
use std::os::unix::fs::PermissionsExt;

const CLAUDE: &str = r#"#!/bin/sh
set -eu
echo claude >> spawns
read -r init
read -r prompt
echo '{"type":"system","subtype":"init","session_id":"session-a"}'
echo '{"type":"result","subtype":"success","session_id":"session-a","result":"checked","is_error":false,"num_turns":1}'
"#;

const CODEX: &str = r#"#!/bin/sh
set -eu
echo codex >> spawns
read -r init
echo '{"id":1,"result":{}}'
read -r initialized
read -r config
echo '{"id":2,"result":{"config":{}}}'
read -r thread
echo '{"id":3,"result":{"thread":{"id":"session-b"}}}'
read -r next
case "$next" in
  *thread/name/set*) echo '{"id":4,"result":{}}'; read -r next; id=5;;
  *) id=4;;
esac
printf '{"id":%d,"result":{"turn":{"id":"t"}}}\n' "$id"
echo '{"method":"turn/completed","params":{"turn":{"id":"t","status":"completed","items":[{"type":"agentMessage","text":"checked"}]}}}'
"#;

fn fixture(
    dir: &Temp,
    preference: Option<CodeAgentId>,
    codex: bool,
) -> (Arc<App>, mpsc::UnboundedReceiver<WorkCall>) {
    fs::create_dir_all(&dir.0).unwrap();
    for (name, script) in [("claude", CLAUDE), ("codex", CODEX)] {
        let path = dir.0.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let (send, requests) = mpsc::unbounded_channel();
    let model = Arc::new(WorkModel(send));
    let owners = Arc::new(Owners::default());
    let mut text = format!(
        "[model]\nname='fixture'\n[claude_code]\ncommand={}\n",
        json!(dir.0.join("claude"))
    );
    if codex {
        text.push_str(&format!(
            "[codex]\ncommand={}\n",
            json!(dir.0.join("codex"))
        ));
    }
    if let Some(id) = preference {
        text.push_str(&format!("[code_agent]\ndefault={}\n", json!(id)));
    }
    let config = crate::config::Config::parse(&text, &dir.0, false).unwrap();
    let mut settings = dir.settings(model.clone());
    settings.configured_default = config.configured_default;
    settings.claude_code =
        Some(ClaudeCode::open(config.claude_code.unwrap(), owners.clone()).unwrap());
    settings.codex = config.codex.map(|cfg| Codex::new(cfg, owners).unwrap());
    let app = App::new(
        model,
        Arc::new(Script::default()),
        Arc::new(InMemoryTapeStore::default()),
        Memory::open(&dir.0).unwrap(),
        settings,
    )
    .unwrap();
    (Arc::new(app), requests)
}

fn ask(turn: WorkCall, tool: &str, args: Value) {
    turn.finish
        .send(LlmResponse {
            message: AssistantMessage {
                tool_calls: vec![call(tool, args)],
                ..Default::default()
            },
            ..Default::default()
        })
        .unwrap();
}

fn result(turn: &WorkCall, error: bool) -> &str {
    let Some(Message::Tool(result)) = turn.request.messages.last() else {
        panic!("expected tool result")
    };
    assert_eq!(result.is_error, error, "{}", result.content);
    &result.content
}

async fn dispatch(
    dir: &Temp,
    default: Option<CodeAgentId>,
    owner: &str,
    target: CodeAgentId,
    resume: Option<&str>,
    disabled: bool,
) {
    let (app, mut requests) = fixture(dir, default, !disabled);
    let preferred = app.code_agents.policy.effective_default().unwrap();
    let other = if target == Claude { CodexId } else { Claude };
    let foreground = async {
        let turn = next_work_call(&mut requests).await;
        let tools = turn
            .request
            .tools
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            tools
                .iter()
                .find(|s| matches!(**s, "codex" | "claude_code")),
            Some(&preferred.spec().tool)
        );
        let args = resume.map_or(json!({}), |id| json!({"session":id}));
        ask(turn, "claude_code", args);
        let turn = next_work_call(&mut requests).await;
        let guidance = result(&turn, true);
        assert!(guidance.contains(target.spec().label), "{guidance}");
        if target == CodexId {
            assert!(!guidance.contains("Claude Code"), "{guidance}");
        }
        if disabled || (owner == "Fix this" && resume.is_none()) {
            ask(
                turn,
                "task_create",
                json!({"prompt":format!("Use {}",other.spec().tool)}),
            );
            let denied = next_work_call(&mut requests).await;
            let message = result(&denied, true);
            assert!(
                message.contains(if disabled {
                    "设置 → Code Agent"
                } else {
                    "configured default"
                }),
                "{message}"
            );
            ask(denied, "task_create", json!({"prompt":"Fix this"}));
        } else {
            // A model-authored reference to both agents must never override the owner.
            let prompt = resume.map_or_else(
                || "Compare Claude Code and Codex".to_owned(),
                |id| format!("Continue {} session {id}", target.spec().label),
            );
            ask(turn, "task_create", json!({"prompt":prompt}));
        }
        let turn = next_work_call(&mut requests).await;
        result(&turn, false);
        turn.finish();
    };
    let (reply, ()) = tokio::join!(app.respond("desktop", owner, None, None), foreground);
    reply.unwrap();
    // Later conversation must not change the choice on a scheduled task.
    app.agent
        .tape("desktop")
        .append(
            EntryKind::Message(Message::User(format!("Now use {}", other.spec().label))),
            Value::Null,
        )
        .await
        .unwrap();
    let (stop, stopping) = oneshot::channel();
    let scheduler = tokio::spawn(app.live.clone().run_until(
        app.agent.clone(),
        Arc::new(WorkOutbox),
        async {
            let _ = stopping.await;
        },
    ));
    let turn = next_work_call(&mut requests).await;
    let args = resume.map_or_else(
        || json!({"prompt":"fix","cwd":dir.0,"title":"Test"}),
        |id| json!({"prompt":"follow up","session":id}),
    );
    ask(turn, other.spec().tool, args.clone());
    let turn = next_work_call(&mut requests).await;
    let denial = result(&turn, true);
    assert!(denial.contains(target.spec().label), "{denial}");
    assert!(
        denial.contains(if disabled {
            "disabled"
        } else if resume.is_some() {
            "belongs to"
        } else {
            target.spec().sessions_tool
        }),
        "{denial}"
    );
    assert!(!dir.0.join("spawns").exists());
    if disabled {
        turn.finish();
    } else {
        ask(turn, target.spec().sessions_tool, json!({}));
        let turn = next_work_call(&mut requests).await;
        result(&turn, false);
        ask(turn, target.spec().tool, args);
        let turn = next_work_call(&mut requests).await;
        assert!(result(&turn, false).contains("checked"));
        turn.finish();
        let spawns = fs::read_to_string(dir.0.join("spawns")).unwrap();
        assert_eq!(spawns, format!("{}\n", target.spec().default_command));
        fs::remove_file(dir.0.join("spawns")).unwrap();
        let sessions = app.code_agents.sessions(target).await.unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["turns"], if resume.is_some() { 2 } else { 1 });
        assert_eq!(sessions[0]["running"], false);
    }
    stop.send(()).unwrap();
    time::timeout(WORK_TIMEOUT, scheduler)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn only_the_default_process_starts_even_when_the_model_prefers_another() {
    for default in [None, Some(Claude), Some(CodexId)] {
        dispatch(
            &Temp::new(),
            default,
            "Fix this",
            default.unwrap_or(Claude),
            None,
            false,
        )
        .await;
    }
}

#[tokio::test]
async fn named_agent_wins_and_disabled_agent_blocks_substitution() {
    dispatch(
        &Temp::new(),
        Some(CodexId),
        "请用 Claude Code 修复",
        Claude,
        None,
        false,
    )
    .await;
    dispatch(
        &Temp::new(),
        Some(Claude),
        "请用 Codex 修复",
        CodexId,
        None,
        false,
    )
    .await;
    dispatch(
        &Temp::new(),
        Some(Claude),
        "请用 Codex 修复",
        CodexId,
        None,
        true,
    )
    .await;
}

#[tokio::test]
async fn sessions_survive_default_switches_without_cross_agent_spawns() {
    for (target, next, id) in [
        (Claude, CodexId, "session-a"),
        (CodexId, Claude, "session-b"),
    ] {
        let dir = Temp::new();
        dispatch(&dir, Some(target), "Fix this", target, None, false).await;
        dispatch(&dir, Some(next), "Continue", target, Some(id), false).await;
    }
}

#[tokio::test]
async fn task_prompt_is_only_a_fallback_when_the_source_has_no_users() {
    let dir = Temp::new();
    let (app, _) = fixture(&dir, Some(CodexId), true);
    let run = RunContext {
        run_id: "dispatch".into(),
        tape: app.agent.tape("cortana:task:7"),
        state: Arc::new(Map::from_iter([
            (cortana_live::THREAD.into(), json!("desktop")),
            (cortana_live::TASK_ID.into(), json!(7)),
        ])),
        step: 1,
    };
    let decide = async |name: &str| {
        app.code_agents
            .before_tool_call(&run, &mut call(name, json!({"session":""})))
            .await
            .unwrap()
    };
    run.tape
        .append(
            EntryKind::Message(Message::User("Use Claude Code".into())),
            Value::Null,
        )
        .await
        .unwrap();
    assert_eq!(decide("claude_code").await, ToolDecision::Proceed);
    assert!(matches!(decide("codex").await, ToolDecision::Deny(_)));
    let source = app.agent.tape("desktop");
    source
        .append(
            EntryKind::Message(Message::User(
                "[MCP prompt] review\nUse Claude Code for this review".into(),
            )),
            Value::Null,
        )
        .await
        .unwrap();
    assert!(
        matches!(decide("claude_code").await, ToolDecision::Deny(s) if s.contains("configured default"))
    );
    assert_eq!(decide("codex").await, ToolDecision::Proceed);
    for message in [
        Message::User("Use Claude Code".into()),
        Message::Assistant(AssistantMessage {
            content: "Done".into(),
            ..Default::default()
        }),
        Message::User(
            "[Desktop reply context.]\n> Claude Code\n[End Desktop reply context]\nFix CLAUDE.md"
                .into(),
        ),
    ] {
        source
            .append(EntryKind::Message(message), Value::Null)
            .await
            .unwrap();
    }
    assert!(
        matches!(decide("claude_code").await, ToolDecision::Deny(s) if s.contains("configured default"))
    );
    assert_eq!(decide("codex").await, ToolDecision::Proceed);
    for text in ["用Claude改", "再用Codex审查"] {
        source
            .append(EntryKind::Message(Message::User(text.into())), Value::Null)
            .await
            .unwrap();
    }
    for tool in ["claude_code", "codex"] {
        assert_eq!(decide(tool).await, ToolDecision::Proceed);
    }
}

#[tokio::test]
async fn missing_default_binary_returns_a_real_error_and_never_runs_the_other_cli() {
    let dir = Temp::new();
    let (app, mut requests) = fixture(&dir, Some(CodexId), true);
    fs::remove_file(dir.0.join("codex")).unwrap();
    schedule_work(&app, "Fix this").await;
    let (stop, stopping) = oneshot::channel();
    let scheduler = tokio::spawn(app.live.clone().run_until(
        app.agent.clone(),
        Arc::new(WorkOutbox),
        async {
            let _ = stopping.await;
        },
    ));
    let args = json!({"prompt":"fix","cwd":dir.0,"title":"Test","session":""});
    ask(next_work_call(&mut requests).await, "codex", args.clone());
    let turn = next_work_call(&mut requests).await;
    let error = result(&turn, true);
    assert!(
        error.contains("No such file") || error.contains("os error 2"),
        "{error}"
    );
    ask(turn, "claude_code", args);
    let turn = next_work_call(&mut requests).await;
    assert!(result(&turn, true).contains("configured default"));
    turn.finish();
    stop.send(()).unwrap();
    time::timeout(WORK_TIMEOUT, scheduler)
        .await
        .unwrap()
        .unwrap();
    assert!(!dir.0.join("spawns").exists());
}
