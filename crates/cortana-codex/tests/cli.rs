#![cfg(unix)]

use std::{
    collections::VecDeque,
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use cortana_codex::{
    Activity, Approval, Approver, Codex, CodexConfig, Observer, OwnerWait, Permission, Question,
    SessionInfo, WaitOutcome,
};
use cortana_core::{BoxError, InMemoryTapeStore, RunContext, Tape, ToolCall, ToolContext};
use serde_json::{Value, json};
use tokio::{sync::Notify, time};

const LIMIT: Duration = Duration::from_secs(5);
const SETUP: &str = r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > arguments
printf '%s\n' "$$" > pid
: > messages
recv() {
    IFS= read -r line
    printf '%s\n' "$line" >> messages
}
recv
echo '{"id":1,"result":{}}'
recv
recv
"#;
const CONFIG: &str = r#"
echo '{"id":2,"result":{"config":{"mcp_servers":{"a":{},"b":{"enabled":true}}}}}'
recv
echo '{"id":3,"result":{"thread":{"id":"session1"}}}'
recv
"#;
const NAME: &str = r#"
echo '{"id":4,"error":{"code":-32601,"message":"old CLI"}}'
recv
"#;
const START: &str = r#"
echo '{"id":5,"result":{"turn":{"id":"turn1"}}}'
"#;
const DONE: &str = r#"
echo '{"method":"turn/completed","params":{"turn":{"id":"turn1","status":"completed","durationMs":1250}}}'
"#;
struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "cortana-codex-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path.canonicalize().unwrap())
    }

    fn registry(&self) -> PathBuf {
        self.0.join("sessions.json")
    }

    fn fake(&self, body: &str) {
        let fake = self.0.join("fake-codex");
        fs::write(&fake, format!("{SETUP}{body}")).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn open(&self, approver: Arc<dyn Approver>) -> Codex {
        Codex::new(
            CodexConfig {
                command: self.0.join("fake-codex"),
                args: vec!["--model".into(), "fake".into()],
                sessions_path: self.registry(),
            },
            approver,
        )
        .unwrap()
    }

    fn turn(&self, prompt: &str) -> Value {
        json!({"prompt":prompt, "cwd":self.0, "title":"First purpose"})
    }

    fn file(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap()
    }

    fn stdin(&self) -> Vec<Value> {
        self.file("messages")
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default)]
struct Owner {
    events: Mutex<Vec<Activity>>,
    waiting: Notify,
    seen: Mutex<Vec<Permission>>,
    asked: Mutex<Vec<Question>>,
    decisions: Mutex<VecDeque<Approval>>,
    answers: Mutex<VecDeque<Option<String>>>,
}

impl Observer for Owner {
    fn on_activity(&self, _: &ToolContext, activity: Activity) {
        self.events.lock().unwrap().push(activity);
    }
}

#[async_trait]
impl Approver for Owner {
    async fn approve(
        &self,
        _: &ToolContext,
        _: &SessionInfo,
        request: &Permission,
        wait: &mut OwnerWait,
    ) -> Approval {
        self.seen.lock().unwrap().push(request.clone());
        wait.enter();
        if request.reason.as_deref() == Some("wait") {
            self.waiting.notify_one();
            std::future::pending::<()>().await;
        }
        self.decisions
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected permission")
    }

    async fn answer(
        &self,
        _: &ToolContext,
        _: &SessionInfo,
        question: &Question,
        wait: &mut OwnerWait,
    ) -> Option<String> {
        self.asked.lock().unwrap().push(question.clone());
        wait.enter();
        self.answers
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected question")
    }
}

async fn invoke(code: &Codex, name: &str, args: Value) -> Result<Value, BoxError> {
    let tool = code
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == name)
        .unwrap();
    let ctx = ToolContext {
        run: RunContext {
            run_id: "test".into(),
            tape: Tape::new("owner", Arc::new(InMemoryTapeStore::default())),
            state: Arc::default(),
            step: 1,
        },
        call: ToolCall {
            id: "call".into(),
            name: name.into(),
            arguments: args.clone(),
        },
    };
    let result = tool.call(&ctx, args).await?;
    Ok(serde_json::from_str(&result)?)
}

async fn turn(code: &Codex, args: Value) -> Result<Value, BoxError> {
    time::timeout(LIMIT, invoke(code, "codex", args))
        .await
        .unwrap()
}

fn verify_handshake(temp: &Temp, resume: bool, title: &str, prompt: &str) {
    assert_eq!(
        temp.file("arguments"),
        "--model\nfake\napp-server\n--listen\nstdio://\n"
    );
    let messages = temp.stdin();
    assert_eq!(
        messages[0],
        json!({"method":"initialize","id":1,"params":{
            "clientInfo":{"name":"cortana","title":"Cortana","version":env!("CARGO_PKG_VERSION")},
            "capabilities":{"experimentalApi":true}
        }})
    );
    assert_eq!(messages[1], json!({"method":"initialized"}));
    assert_eq!(
        messages[2],
        json!({"method":"config/read","id":2,"params":{"includeLayers":false,"cwd":temp.0}})
    );
    assert_eq!(
        messages[3]["method"],
        if resume {
            "thread/resume"
        } else {
            "thread/start"
        }
    );
    let thread = &messages[3]["params"];
    assert_eq!(
        thread["threadId"],
        if resume {
            json!("session1")
        } else {
            Value::Null
        }
    );
    assert!(thread.get("sandbox").is_none());
    assert_eq!(thread["persistExtendedHistory"], true);
    let config = &thread["config"];
    assert_eq!(config["default_permissions"], "cortana");
    let profile = &config["permissions"]["cortana"];
    assert_eq!(profile["extends"], ":read-only");
    assert_eq!(profile["network"]["enabled"], false);
    assert_eq!(profile["filesystem"]["~/.ssh"], "none");
    assert_eq!(profile["filesystem"]["~/.cortana"], "none");
    assert_eq!(
        profile["filesystem"][format!("{}/.env", temp.0.display())],
        "none"
    );
    assert_eq!(
        profile["filesystem"][format!("{}/**/.env", temp.0.display())],
        "none"
    );
    assert_eq!(
        profile["filesystem"][temp.registry().to_str().unwrap()],
        "none"
    );
    assert_eq!(config["features.default_mode_request_user_input"], true);
    for key in [
        "view_image",
        "apps",
        "plugins",
        "image_generation",
        "computer_use",
        "browser_use",
        "browser_use_external",
        "multi_agent",
        "request_permissions",
    ] {
        assert_eq!(config[format!("features.{key}")], false);
    }
    assert_eq!(config["web_search"], "disabled");
    for server in ["a", "b"] {
        assert_eq!(config[format!("mcp_servers.{server}.enabled")], false);
    }
    assert_eq!(
        messages[4],
        json!({"method":"thread/name/set","id":4,"params":{"threadId":"session1","name":title}})
    );
    assert_eq!(messages[5]["method"], "turn/start");
    let turn = &messages[5]["params"];
    for obj in [thread, turn] {
        assert_eq!(obj["cwd"], json!(temp.0));
        assert_eq!(obj["approvalsReviewer"], "user");
        assert_eq!(obj["approvalPolicy"], "untrusted");
    }
    assert_eq!(turn["threadId"], "session1");
    assert_eq!(
        turn["input"],
        json!([{"type":"text","text":prompt,"text_elements":[]}])
    );
    assert_eq!(
        turn["sandboxPolicy"],
        json!({"type":"readOnly","networkAccess":false})
    );
}

#[tokio::test]
async fn locks_down_start_and_resume_preserving_history_and_final_answers() {
    let temp = Temp::new();
    let owner = Arc::new(Owner::default());
    let code = temp.open(owner.clone());
    code.on_activity(owner.clone());
    let events = r#"
echo '{"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":{"inputTokens":0},"total":{"inputTokens":4096}}}}'
echo '{"method":"item/completed","params":{"item":{"type":"agentMessage","phase":"final_answer","text":"done"}}}'
echo '{"method":"item/completed","params":{"item":{"type":"agentMessage","text":"comment"}}}'
echo '{"method":"turn/completed","params":{"turn":{"id":"old","status":"failed"}}}'
"#;
    temp.fake(&format!("{CONFIG}{NAME}{START}{events}{DONE}"));
    let first = turn(&code, temp.turn("first")).await.unwrap();
    verify_handshake(&temp, false, "First purpose", "first");
    assert_eq!(first["result"], "done");
    assert_eq!(first["duration_seconds"], 1.25);
    assert_eq!(first["status"], "success");
    assert_eq!(
        owner.events.lock().unwrap().as_slice(),
        [
            Activity::Session {
                session_id: "session1".into()
            },
            Activity::ContextTokens { tokens: 4096 }
        ]
    );
    let events = r#"
echo '{"method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":{"inputTokens":100},"total":{"inputTokens":4996}}}}'
echo '{"method":"item/agentMessage/delta","params":{"itemId":"old","delta":"ignore"}}'
echo '{"method":"item/agentMessage/delta","params":{"itemId":"m","delta":"part"}}'
echo '{"method":"item/agentMessage/delta","params":{"itemId":"m","delta":" two"}}'
echo '{"method":"turn/completed","params":{"turn":{"id":"turn1","status":"failed","error":{"message":"cannot finish"}}}}'
"#;
    temp.fake(&format!("{CONFIG}{NAME}{START}{events}"));
    let code = temp.open(owner.clone());
    let next = turn(
        &code,
        json!({"session":"session1","prompt":"second","title":"New"}),
    )
    .await
    .unwrap();
    verify_handshake(&temp, true, "New", "second");
    assert_eq!(next["result"], "part two\ncannot finish");
    assert_eq!(next["status"], "error");
    temp.fake(&format!("{CONFIG}{}",r#"
echo '{"id":4,"result":{"turn":{"id":"t"}}}'
echo '{"method":"turn/completed","params":{"turn":{"id":"t","status":"completed","items":[{"type":"agentMessage","text":"from turn"}]}}}'
"#));
    let third = turn(&code, json!({"session":"session1","prompt":"third"}))
        .await
        .unwrap();
    assert_eq!(third["result"], "from turn");
    assert_eq!(temp.stdin()[4]["method"], "turn/start");
    let list = invoke(
        &code,
        "codex_sessions",
        json!({"cwd":temp.0.join("sub"), "limit":1}),
    )
    .await
    .unwrap();
    assert_eq!(list[0]["title"], "New");
    assert_eq!(list[0]["turns"], 3);
    assert_eq!(
        invoke(
            &code,
            "codex_sessions",
            json!({"cwd":temp.0.with_extension("other")})
        )
        .await
        .unwrap(),
        json!([])
    );
    let detail = invoke(&code, "codex_sessions", json!({"session":"session1"}))
        .await
        .unwrap();
    assert_eq!(detail["history"][0]["prompt"], "first");
    assert_eq!(detail["history"][0]["duration_ms"], 1250);
    assert_eq!(detail["history"][1]["result"], "part two\ncannot finish");
    assert_eq!(detail["history"][1]["context_tokens"], 100);
    assert_eq!(detail["history"][2]["status"], "success");
    assert_eq!(detail["running"], false);
    assert!(temp.0.join("sessions.json.lock").exists());
    assert!(!temp.0.join("sessions.json.tmp").exists());
    assert!(
        invoke(&code, "codex_sessions", json!({"limit":51}))
            .await
            .is_err()
    );
}

fn request(method: &str, params: Value) -> String {
    let message = json!({"method":method,"id":"server","params":params});
    format!(
        "printf '%s\\n' '{}'\nrecv\n",
        message.to_string().replace('\'', "'\\''")
    )
}

#[tokio::test]
async fn reviews_unwrapped_commands_patches_permissions_and_questions_once() {
    let temp = Temp::new();
    let owner = Arc::new(Owner::default());
    let code = temp.open(owner.clone());
    code.on_activity(owner.clone());
    let deny = || Approval::Deny {
        message: "refused".into(),
    };
    owner.decisions.lock().unwrap().extend([
        Approval::AllowAlways,
        deny(),
        Approval::Allow,
        deny(),
        Approval::Allow,
        deny(),
    ]);
    owner
        .answers
        .lock()
        .unwrap()
        .extend([Some("a, b".into()), Some("x, y".into()), None]);
    let commands = "item/commandExecution/requestApproval";
    let patch = "item/fileChange/requestApproval";
    let grant = "item/permissions/requestApproval";
    let permissions = json!({"fileSystem":{"read":["a"],"write":["b"],"entries":[{"path":{"path":"c"}},{"path":{"pattern":"d/*"}}]}});
    let events = [
        r#"
echo '{"method":"item/started","params":{"item":{"type":"commandExecution","id":"cmd","command":"git status --secret"}}}'
"#.to_owned(),
        request(commands,json!({"itemId":"cmd","command":"/bin/zsh -lc 'git status'","cwd":"/other's path","networkApprovalContext":{"host":"example.test"}})),
        request(commands,json!({"kind":"writeStdin","command":"text"})),
        r#"
echo '{"method":"item/completed","params":{"item":{"type":"commandExecution","id":"cmd","exitCode":1}}}'
echo '{"method":"item/started","params":{"item":{"type":"fileChange","id":"patch","changes":[]}}}'
echo '{"method":"item/fileChange/patchUpdated","params":{"itemId":"patch","item":{"changes":[{"path":"a","kind":{"move_path":"b"}},{"path":"c"},{"path":"a"}]}}}'
"#.into(),
        request(patch,json!({"itemId":"patch","grantRoot":"/repo"})),
        request(patch,json!({"itemId":"patch","reason":"edit","changes":[{"path":"d"}]})),
        r#"
echo '{"method":"item/completed","params":{"item":{"type":"fileChange","id":"patch","status":"declined"}}}'
"#.into(),
        request(grant,json!({"permissions":permissions,"cwd":"/cwd"})),
        request(grant,json!({"permissions":permissions})),
        request("item/tool/requestUserInput",json!({"questions":[
            {"id":"q1","header":"one","question":"one","multi_select":true,"options":[{"label":"a","description":"first"},{"label":"b"}]},
            {"id":"q2","question":"two","isSecret":true,"options":null},
            {"id":"q3","question":"three"},{"id":"q4","question":"skip"}
        ]})),
        request("mcpServer/elicitation/request",json!({})),
        request("applyPatchApproval",json!({})),
        request("execCommandApproval",json!({})),
        request("other/request",json!({})),
    ].concat();
    temp.fake(&format!("{CONFIG}{NAME}{START}{events}{DONE}"));
    let result = turn(&code, temp.turn("go")).await.unwrap();
    let seen = owner.seen.lock().unwrap();
    assert_eq!(
        seen[0].input["command"],
        r#"cd -- '/other'\''s path' && git status"#
    );
    assert_eq!(seen[0].blocked_path, Some("/other's path".into()));
    assert_eq!(seen[0].input["network"]["host"], "example.test");
    assert_eq!(
        seen[0].reason.as_deref(),
        Some("Network access to example.test")
    );
    assert_eq!(seen[1].tool, "WriteStdin");
    assert_eq!(seen[2].input["paths"], json!(["a", "b", "c"]));
    assert_eq!(seen[2].input["file_path"], "a");
    assert_eq!(seen[3].input["paths"], json!(["a", "b", "c", "d"]));
    assert_eq!(seen[2].blocked_path, Some("/repo".into()));
    assert_eq!(seen[4].input["paths"], json!(["a", "b", "c", "d/*"]));
    assert!(seen.iter().all(|req| req.suggestions.is_empty()));
    assert_eq!(result["denied"][1]["tool"], "ApplyPatch");
    assert_eq!(result["denied"][1]["reason"], "refused");
    assert_eq!(result["denied"][2]["tool"], "RequestPermissions");
    let asked = owner.asked.lock().unwrap();
    assert_eq!(asked.len(), 3);
    assert!(asked[1].is_secret);
    let messages = temp.stdin();
    let replies = &messages[6..];
    for (idx, decision) in ["accept", "decline", "accept", "decline"]
        .iter()
        .enumerate()
    {
        assert_eq!(
            replies[idx],
            json!({"id":"server","result":{"decision":decision}})
        );
    }
    assert_eq!(
        replies[4]["result"],
        json!({"permissions":permissions,"scope":"turn","strictAutoReview":true})
    );
    assert_eq!(
        replies[5]["result"],
        json!({"permissions":{},"scope":"turn"})
    );
    assert_eq!(
        replies[6]["result"],
        json!({"answers":{"q1":{"answers":["a","b"]},"q2":{"answers":["x, y"]}}})
    );
    assert_eq!(replies[7]["result"]["action"], "decline");
    for reply in &replies[8..=9] {
        assert_eq!(
            reply["result"]["decision"]["denied"]["rejection"],
            "Legacy approval requests are disabled."
        );
    }
    assert_eq!(replies[10]["error"]["code"], -32601);
    let events = owner.events.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Activity::WaitingOwner { .. }))
            .count(),
        7
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(
                e,
                Activity::Tool {
                    done: true,
                    is_error: true,
                    ..
                }
            ))
            .count(),
        2
    );
    assert!(!format!("{events:?}").contains("--secret"));
}

#[tokio::test]
async fn fail_closed_on_setup_errors_and_invalid_arguments() {
    let temp = Temp::new();
    let code = temp.open(Arc::new(Owner::default()));
    for args in [
        json!({"prompt":"x","cwd":temp.0}),
        json!({"prompt":"x","session":"other"}),
        json!({"session":"other","cwd":temp.0,"prompt":"x"}),
        temp.turn(" "),
    ] {
        assert!(turn(&code, args).await.is_err());
    }
    for error in [
        json!({"error":{"message":"no config"}}),
        json!({"result":{"config":{"mcp_servers":[]}}}),
        json!({"result":{}}),
    ] {
        let mut rpc = error;
        rpc["id"] = json!(2);
        temp.fake(&format!("echo '{rpc}'\nrecv\n"));
        assert!(turn(&code, temp.turn("x")).await.is_err());
        assert_eq!(temp.stdin().len(), 3);
        assert!(!temp.registry().exists());
    }
    temp.fake(&format!("{CONFIG}{NAME}{START}{DONE}"));
    turn(&code, temp.turn("x")).await.unwrap();
    temp.fake(&CONFIG.replace("session1", "wrong"));
    let error = turn(&code, json!({"session":"session1","prompt":"go"}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("wrong"));
}

#[tokio::test]
async fn cancel_during_approval_kills_child_releases_flight_and_interrupts_wait() {
    let temp = Temp::new();
    let owner = Arc::new(Owner::default());
    let code = temp.open(owner.clone());
    code.on_activity(owner.clone());
    let event = request(
        "item/commandExecution/requestApproval",
        json!({"reason":"wait","command":"ls"}),
    );
    temp.fake(&format!(
        "{CONFIG}{NAME}{START}{}exec sleep 60\n",
        event.trim_end_matches("recv\n")
    ));
    let mut run = Box::pin(turn(&code, temp.turn("slow")));
    tokio::select! {
        result = &mut run => panic!("unexpected result {result:?}"),
        _ = owner.waiting.notified() => {}
    }
    let independent = temp.open(owner.clone());
    assert_eq!(
        invoke(
            &independent,
            "codex_sessions",
            json!({"session":"session1"})
        )
        .await
        .unwrap()["running"],
        true
    );
    let error = turn(
        &independent,
        json!({"session":"session1","prompt":"other process"}),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Codex session session1 is already running"
    );
    let error = turn(&code, json!({"session":"session1","prompt":"again"}))
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Codex session session1 is already running"
    );
    let list = || invoke(&code, "codex_sessions", json!({}));
    assert_eq!(list().await.unwrap()[0]["running"], true);
    drop(run);
    let pid = temp.file("pid");
    time::timeout(LIMIT, async {
        while Command::new("/bin/kill")
            .args(["-0", pid.trim()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
        {
            time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(list().await.unwrap()[0]["running"], false);
    assert!(matches!(
        owner.events.lock().unwrap().last(),
        Some(Activity::Resumed {
            outcome: WaitOutcome::Interrupted,
            ..
        })
    ));
}

#[tokio::test]
async fn child_exit_interrupts_a_pending_owner_request() {
    let temp = Temp::new();
    let owner = Arc::new(Owner::default());
    let code = temp.open(owner.clone());
    code.on_activity(owner.clone());
    let event = request(
        "item/commandExecution/requestApproval",
        json!({"reason":"wait","command":"pwd"}),
    );
    temp.fake(&format!(
        "{CONFIG}{NAME}{START}{}while [ ! -f release ]; do sleep 0.05; done\nexit 9\n",
        event.trim_end_matches("recv\n")
    ));
    let mut run = Box::pin(turn(&code, temp.turn("go")));
    tokio::select! {
        result = &mut run => panic!("early exit {result:?}"),
        _ = owner.waiting.notified() => {}
    }
    fs::write(temp.0.join("release"), "").unwrap();
    assert!(
        run.await
            .unwrap_err()
            .to_string()
            .contains("exited without a result")
    );
    assert!(matches!(
        owner.events.lock().unwrap().last(),
        Some(Activity::Resumed {
            outcome: WaitOutcome::Interrupted,
            ..
        })
    ));
}

#[tokio::test]
async fn initialize_failure_stops_before_config_or_thread_creation() {
    let temp = Temp::new();
    let code = temp.open(Arc::new(Owner::default()));
    temp.fake("");
    fs::write(
        temp.0.join("fake-codex"),
        SETUP.replace(r#""result":{}"#, r#""error":{"message":"unavailable"}"#),
    )
    .unwrap();
    assert!(
        turn(&code, temp.turn("go"))
            .await
            .unwrap_err()
            .to_string()
            .contains("initialize failed: unavailable")
    );
    assert_eq!(temp.stdin().len(), 1);
    assert!(!temp.registry().exists());
}
