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
use cortana_claude_code::{
    Activity, Approval, Approver, ClaudeCode, ClaudeCodeConfig, Observer, Permission, Question,
    SessionInfo, WaitOutcome,
};
use cortana_core::{BoxError, InMemoryTapeStore, RunContext, Tape, ToolCall, ToolContext};
use serde_json::{Value, json};
use tokio::{sync::Notify, time};

const LIMIT: Duration = Duration::from_secs(5);
const REAL_CLI_LIMIT: Duration = Duration::from_secs(120);
const ARGS: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--permission-prompt-tool",
    "stdio",
];
const START: &str = r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > arguments
pwd > directory
IFS= read -r initialize
IFS= read -r prompt
printf '%s\n%s\n' "$initialize" "$prompt" > stdin.jsonl
"#;
const READ_RESPONSE: &str = r#"
IFS= read -r response
printf '%s\n' "$response" >> stdin.jsonl
"#;

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "cortana-claude-{}-{}",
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
        let fake = self.0.join("fake-claude");
        fs::write(&fake, format!("{START}{body}")).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn open(&self, approver: Arc<dyn Approver>) -> ClaudeCode {
        ClaudeCode::open(
            ClaudeCodeConfig {
                command: self.0.join("fake-claude"),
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
        self.file("stdin.jsonl")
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
    approvals: Mutex<VecDeque<Approval>>,
    seen: Mutex<Vec<Permission>>,
    replies: Mutex<VecDeque<Option<String>>>,
    asked: Mutex<Vec<Question>>,
}

#[async_trait]
impl Approver for Owner {
    async fn approve(
        &self,
        run: &RunContext,
        session: &SessionInfo,
        request: &Permission,
    ) -> Approval {
        assert_eq!(run.tape.name(), "owner");
        assert_eq!(session.id, "test-sid");
        self.seen.lock().unwrap().push(request.clone());
        self.approvals
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Approval::Allow)
    }

    async fn answer(&self, _: &RunContext, _: &SessionInfo, question: &Question) -> Option<String> {
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected question");
        self.asked.lock().unwrap().push(question.clone());
        reply
    }
}

async fn invoke(code: &ClaudeCode, name: &str, args: Value) -> Result<Value, BoxError> {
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

async fn turn_within(code: &ClaudeCode, args: Value, limit: Duration) -> Result<Value, BoxError> {
    time::timeout(limit, invoke(code, "claude_code", args))
        .await
        .map_err(|_| -> BoxError {
            format!("claude_code turn timed out after {}s", limit.as_secs()).into()
        })?
}

async fn turn(code: &ClaudeCode, args: Value) -> Result<Value, BoxError> {
    time::timeout(LIMIT, invoke(code, "claude_code", args))
        .await
        .unwrap()
}

async fn list(code: &ClaudeCode) -> Vec<Value> {
    invoke(code, "claude_code_sessions", json!({}))
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

fn emit(event: Value) -> String {
    format!(
        "printf '%s\\n' '{}'\n",
        event.to_string().replace('\'', "'\\''")
    )
}

fn init() -> String {
    emit(json!({"type":"system","subtype":"init","session_id":"test-sid"}))
}

fn result(text: &str) -> String {
    emit(json!({
        "type":"result", "subtype":"success", "is_error":false, "result":text,
        "session_id":"test-sid", "num_turns":2, "duration_ms":1250, "total_cost_usd":0.008,
        "permission_denials":[{"tool_name":"Bash","tool_input":{"command":"pwd"},"tool_use_id":"ignored"}]
    }))
}

fn control(id: &str, request: Value) -> String {
    format!(
        "{}{READ_RESPONSE}",
        emit(json!({"type":"control_request","request_id":id,"request":request}))
    )
}

fn response(id: &str, reply: Value) -> Value {
    json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":reply}})
}

#[tokio::test]
async fn persists_init_even_on_failure_and_resumes_with_the_updated_title() {
    let temp = Temp::new();
    temp.fake(&format!(
        "{}printf 'first turn failed' >&2\nexit 7\n",
        init()
    ));
    let code = temp.open(Arc::new(Owner::default()));
    let prompt = format!("A request with\n{}", "悦".repeat(310));
    let error = turn(&code, temp.turn(&prompt))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("exited without a result") && error.contains("first turn failed"),
        "{error}"
    );
    assert_eq!(
        temp.file("arguments").lines().collect::<Vec<_>>(),
        [ARGS, &["--name", "First purpose", "--model", "fake"]].concat()
    );
    assert_eq!(temp.file("directory").trim(), temp.0.to_str().unwrap());
    let received = temp.stdin();
    let first_uuid = received[1]["uuid"].as_str().unwrap();
    let parts = first_uuid.split('-').collect::<Vec<_>>();
    assert_eq!(
        parts.iter().map(|part| part.len()).collect::<Vec<_>>(),
        [8, 4, 4, 4, 12],
    );
    assert!(
        parts
            .iter()
            .all(|part| part.bytes().all(|byte| byte.is_ascii_hexdigit()))
    );
    assert_eq!(first_uuid.as_bytes()[14], b'4');
    assert!(b"89ab".contains(&first_uuid.as_bytes()[19]));
    assert_eq!(
        received,
        [
            json!({"type":"control_request","request_id":"init","request":{"subtype":"initialize"}}),
            json!({"type":"user","message":{"role":"user","content":prompt},"parent_tool_use_id":null,"session_id":"","uuid":first_uuid}),
        ]
    );
    let saved = list(&code).await.remove(0);
    assert!(saved["created"].as_u64().unwrap() > 0);
    assert_eq!(saved["last_used"], saved["created"]);
    assert_eq!(saved["title"], "First purpose");
    assert_eq!(saved["turns"], 0);
    assert_eq!(saved["context_tokens"], 0);
    assert_eq!(
        saved["last_prompt"],
        format!("{}…", prompt.chars().take(300).collect::<String>())
    );
    assert_eq!(saved["last_result"], "");
    assert_eq!(saved["running"], false);

    temp.fake(&[
        init(),
        emit(json!({"type":"system","subtype":"other"})),
        emit(json!({"type":"control_response","response":{"subtype":"success","request_id":"init"}})),
        emit(json!({"type":"assistant","message":{"usage":{"input_tokens":999}}})),
        emit(json!({"type":"assistant","message":{"usage":{
            "input_tokens":8, "cache_creation_input_tokens":10, "cache_read_input_tokens":25, "output_tokens":9
        }}})),
        result("Finished"),
        "if ! IFS= read -r unused; then touch stdin-closed; fi\n".into(),
    ].concat());
    let code = temp.open(Arc::new(Owner::default()));
    let reply = turn(
        &code,
        json!({"prompt":"Follow-up", "session":"test-sid", "title":"New purpose"}),
    )
    .await
    .unwrap();
    assert_eq!(
        temp.file("arguments").lines().collect::<Vec<_>>(),
        [ARGS, &["--resume", "test-sid", "--model", "fake"]].concat()
    );
    assert_ne!(temp.stdin()[1]["uuid"], first_uuid);
    assert!(temp.0.join("stdin-closed").exists());
    assert_eq!(
        reply,
        json!({
            "session":"test-sid","title":"New purpose","cwd":temp.0,"status":"success",
            "result":"Finished","duration_seconds":1.25,"cost_usd":0.008,
            "denied":[{"tool":"Bash","input":"{\"command\":\"pwd\"}"}]
        })
    );
    let updated = list(&code).await.remove(0);
    assert!(updated["last_used"].as_u64().unwrap() >= saved["last_used"].as_u64().unwrap());
    assert_eq!(
        updated,
        json!({
            "id":"test-sid","title":"New purpose","cwd":temp.0,"created":saved["created"],
            "last_used":updated["last_used"],"turns":1,"context_tokens":43,
            "last_prompt":"Follow-up","last_result":"Finished","running":false,
        })
    );
    turn(
        &code,
        json!({"prompt":"Continue again", "session":"test-sid"}),
    )
    .await
    .unwrap();
    assert_eq!(list(&code).await[0]["turns"], 2);
}

#[tokio::test]
async fn resumed_turn_waits_for_its_own_result() {
    let temp = Temp::new();
    temp.fake(&[init(), result("Started")].concat());
    let code = temp.open(Arc::new(Owner::default()));
    let first = turn(&code, temp.turn("Start a background task"))
        .await
        .unwrap();

    let task_result = json!({
        "type":"result", "subtype":"success", "session_id":"test-sid",
        "origin":{"kind":"task-notification"}, "num_turns":0, "result":"",
    });
    for correlation in [
        r#""user_message_uuid":"%s""#,
        r#""user_message_uuids":["00000000-0000-4000-8000-000000000000","%s"]"#,
    ] {
        temp.fake(&[
            init(),
            emit(task_result.clone()),
            init(),
            emit(json!({
                "type":"result", "subtype":"success", "session_id":"test-sid",
                "user_message_uuid":"00000000-0000-4000-8000-000000000000",
                "result":"Reply to another message",
            })),
            control("allow", json!({
                "subtype":"can_use_tool", "tool_name":"Bash", "input":{"command":"pwd"},
            })),
            emit(json!({"type":"assistant","message":{"usage":{"input_tokens":8}}})),
            format!(r#"uuid=${{prompt#*'"uuid":"'}}
uuid=${{uuid%%\"*}}
printf '{{"type":"result","subtype":"success","session_id":"test-sid",{correlation},"result":"pong"}}\n%s\n' "$uuid" '{task_result}'
IFS= read -r unused || true
"#),
        ].concat());

        let reply = turn(&code, json!({"prompt":"Ping", "session":first["session"]}))
            .await
            .unwrap();
        assert_eq!(reply["result"], "pong");
    }
    let saved = list(&code).await.remove(0);
    assert_eq!(saved["turns"], 3);
    assert_eq!(saved["context_tokens"], 8);
}

#[tokio::test]
async fn sends_allow_always_deny_and_unsupported_responses() {
    let temp = Temp::new();
    let input = json!({"command":"pwd"});
    let rules = json!({"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"pwd"}],"behavior":"allow","destination":"localSettings"});
    let dirs = json!({"type":"addDirectories","directories":["/tmp/x"],"destination":"session"});
    let mode = json!({"type":"setMode","mode":"acceptEdits","destination":"session"});
    let mut request = json!({
        "subtype":"can_use_tool","tool_name":"Bash","input":input,
        "description":"Show the directory","blocked_path":"/tmp/x","tool_use_id":"tool",
        "permission_suggestions":[rules, mode, dirs],
    });
    let mut script = [
        init(),
        control("allow", request.clone()),
        control("always", request.clone()),
        control("deny", request.clone()),
    ]
    .concat();
    request["permission_suggestions"] = json!([mode]);
    script.push_str(&control("no-always", request));
    script.push_str(&control("unknown", json!({"subtype":"something_else"})));
    script.push_str(&result("Finished"));
    temp.fake(&script);
    let owner = Arc::new(Owner {
        approvals: Mutex::new(VecDeque::from([
            Approval::Allow,
            Approval::AllowAlways,
            Approval::Deny(Some("Use the project directory.".into())),
            Approval::AllowAlways,
        ])),
        ..Default::default()
    });
    turn(&temp.open(owner.clone()), temp.turn("Test approval"))
        .await
        .unwrap();
    let seen = owner.seen.lock().unwrap();
    assert_eq!(seen[0].tool, "Bash");
    assert_eq!(seen[0].description.as_deref(), Some("Show the directory"));
    assert_eq!(seen[0].blocked_path.as_deref(), Some("/tmp/x"));
    assert_eq!(
        seen.iter()
            .map(|request| request.can_always)
            .collect::<Vec<_>>(),
        [true, true, true, false]
    );
    assert_eq!(
        temp.stdin()[2..],
        [
            response("allow", json!({"behavior":"allow","updatedInput":input})),
            response(
                "always",
                json!({"behavior":"allow","updatedInput":input,"updatedPermissions":[rules,dirs]})
            ),
            response(
                "deny",
                json!({"behavior":"deny","message":"Use the project directory."})
            ),
            response(
                "no-always",
                json!({"behavior":"allow","updatedInput":input})
            ),
            json!({"type":"control_response","response":{"subtype":"error","request_id":"unknown","error":"unsupported"}})
        ]
    );
}

#[tokio::test]
async fn answers_questions_in_order_and_stops_the_group_on_skip() {
    let temp = Temp::new();
    let options =
        json!([{"label":"One","description":"First"},{"label":"Two","description":"Second"}]);
    let questions = json!([
        {"question":"Choose all?", "header":"Items", "options":options, "multiSelect":true},
        {"question":"Choose one?", "header":"Item", "options":options, "multiSelect":false},
    ]);
    let input = json!({"questions":questions, "other":"preserved"});
    let request = |input: Value| {
        json!({
            "subtype":"can_use_tool","tool_name":"AskUserQuestion","requires_user_interaction":true,"input":input
        })
    };
    let mut skip = questions.as_array().unwrap().clone();
    skip.push(
        json!({"question":"Never asked?", "header":"Skip", "options":options, "multiSelect":false}),
    );
    temp.fake(
        &[
            init(),
            control("answer", request(input.clone())),
            control("skip", request(json!({"questions":skip}))),
            result("Finished"),
        ]
        .concat(),
    );
    let owner = Arc::new(Owner {
        replies: Mutex::new(VecDeque::from([
            Some("One, Two".into()),
            Some("a custom answer".into()),
            Some("Two".into()),
            None,
        ])),
        ..Default::default()
    });
    turn(&temp.open(owner.clone()), temp.turn("Ask questions"))
        .await
        .unwrap();
    assert!(owner.seen.lock().unwrap().is_empty());
    let asked = owner.asked.lock().unwrap();
    assert_eq!(
        asked
            .iter()
            .map(|q| q.question.as_str())
            .collect::<Vec<_>>(),
        ["Choose all?", "Choose one?", "Choose all?", "Choose one?"]
    );
    assert!(asked[0].multi_select);
    assert!(!asked[1].multi_select);
    assert_eq!(asked[0].options[1].label, "Two");
    assert_eq!(asked[0].options[1].description, "Second");
    let received = temp.stdin();
    let mut answered = input;
    answered["answers"] = json!({"Choose all?":"One, Two", "Choose one?":"a custom answer"});
    assert_eq!(
        received[2],
        response(
            "answer",
            json!({"behavior":"allow","updatedInput":answered})
        )
    );
    assert_eq!(received[3]["response"]["request_id"], "skip");
    assert_eq!(received[3]["response"]["response"]["behavior"], "deny");
    assert!(
        received[3]["response"]["response"]["message"]
            .as_str()
            .unwrap()
            .contains("owner skipped")
    );
}

#[tokio::test]
async fn rejects_bad_arguments_and_reports_spawn_failure() {
    let temp = Temp::new();
    let code = temp.open(Arc::new(Owner::default()));
    fs::write(temp.0.join("file"), "").unwrap();
    for (args, detail) in [
        (
            json!({"prompt":"p","session":"missing"}),
            "Unknown Claude Code session missing",
        ),
        (
            json!({"prompt":"p","session":"missing","cwd":temp.0}),
            "cwd is only allowed",
        ),
        (
            json!({"prompt":"p","title":"t"}),
            "absolute path to an existing directory",
        ),
        (
            json!({"prompt":"p","title":"t","cwd":"."}),
            "absolute path to an existing directory",
        ),
        (
            json!({"prompt":"p","title":"t","cwd":temp.0.join("missing")}),
            "existing directory",
        ),
        (
            json!({"prompt":"p","title":"t","cwd":temp.0.join("file")}),
            "existing directory",
        ),
        (json!({"prompt":"p","cwd":temp.0}), "title is required"),
        (
            json!({"prompt":"p","title":"  ","cwd":temp.0}),
            "title must be nonempty",
        ),
        (
            json!({"prompt":"  ","cwd":temp.0}),
            "prompt must be nonempty",
        ),
        (temp.turn("valid"), "Could not start Claude Code"),
    ] {
        let error = turn(&code, args).await.unwrap_err().to_string();
        assert!(error.contains(detail), "expected {detail}, got {error}");
    }
    assert!(list(&code).await.is_empty());
}

#[tokio::test]
async fn drains_stderr_and_reports_only_its_tail_without_a_result() {
    let temp = Temp::new();
    temp.fake(&format!(
        "{}printf 'discard this\\n' >&2\nyes 'diagnostic' | head -c 100000 >&2\nprintf '\\nlast diagnostic\\n' >&2\nexit 4\n",
        emit(json!({
            "type":"result", "subtype":"success", "origin":{"kind":"task-notification"},
            "result":"",
        })),
    ));
    let code = temp.open(Arc::new(Owner::default()));
    let error = turn(&code, temp.turn("p")).await.unwrap_err().to_string();
    assert!(error.contains("exited without a result"));
    assert!(error.ends_with("last diagnostic"));
    assert!(!error.contains("discard this"));
    assert!(error.len() < 4250);
}

#[tokio::test]
async fn reports_redacted_tool_and_approval_activities_from_stream_json() {
    #[derive(Default)]
    struct Capture(Mutex<Vec<(String, Activity)>>);

    impl Observer for Capture {
        fn on_activity(&self, ctx: &ToolContext, activity: Activity) {
            self.0.lock().unwrap().push((ctx.call.id.clone(), activity));
        }
    }

    let temp = Temp::new();
    let script = [
        init(),
        emit(json!({
            "type": "assistant",
            "message": {
                "usage": {"input_tokens": 120, "cache_read_input_tokens": 30},
                "content": [
                    {"type": "text", "text": "Inspecting src/main.rs with token sk-secret1234567890"},
                    {"type": "tool_use", "id": "tu_1", "name": "Write", "input": {
                        "file_path": "/tmp/work/app.rs",
                        "content": "const PRIVATE_BODY: &str = \"never-leak-this\";",
                    }},
                    {"type": "tool_use", "id": "tu_2", "name": "Bash", "input": {
                        "command": "TOKEN=topsecret cargo test",
                    }},
                ],
            }
        })),
        control(
            "perm-1",
            json!({
                "subtype": "can_use_tool",
                "tool_name": "Bash",
                "input": {"command": "API_KEY=secret123 cargo test"},
                "description": "Run tests",
                "tool_use_id": "tu_2",
            }),
        ),
        emit(json!({
            "type": "user",
            "message": {
                "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": "raw secret stdout", "is_error": false},
                    {"type": "tool_result", "tool_use_id": "tu_2", "content": "boom stderr", "is_error": true},
                ],
            }
        })),
        result("Completed"),
    ]
    .concat();
    temp.fake(&script);

    let owner = Arc::new(Owner {
        approvals: Mutex::new(VecDeque::from([Approval::Allow])),
        ..Default::default()
    });
    let code = temp.open(owner);
    let capture = Arc::new(Capture::default());
    code.on_activity(capture.clone());

    turn(&code, temp.turn("Check activity")).await.unwrap();

    let events = capture.0.lock().unwrap();
    assert!(events.iter().all(|(call_id, _)| call_id == "call"));
    let activities: Vec<&Activity> = events.iter().map(|(_, activity)| activity).collect();
    assert!(activities.contains(&&Activity::Session {
        session_id: "test-sid".into(),
    }));
    assert!(activities.contains(&&Activity::ContextTokens { tokens: 150 }));
    assert!(activities.contains(&&Activity::ToolStarted {
        tool_id: "tu_1".into(),
        name: "Write".into(),
        summary: Some("/tmp/work/app.rs".into()),
    }));
    assert!(activities.contains(&&Activity::ToolFinished {
        tool_id: "tu_1".into(),
        is_error: false,
    }));
    assert!(activities.contains(&&Activity::ToolFinished {
        tool_id: "tu_2".into(),
        is_error: true,
    }));
    let wait_index = activities
        .iter()
        .position(|activity| {
            matches!(
                activity,
                Activity::WaitingOwner {
                    tool_id,
                    tool,
                    summary,
                } if tool_id.as_deref() == Some("tu_2")
                    && tool == "Bash"
                    && summary.as_deref() == Some("cargo test")
            )
        })
        .expect("correlated waiting owner activity");
    let resume_index = activities
        .iter()
        .position(|activity| {
            matches!(
                activity,
                Activity::Resumed {
                    tool_id,
                    outcome: WaitOutcome::Allowed,
                } if tool_id.as_deref() == Some("tu_2")
            )
        })
        .expect("allowed resumed activity");
    assert!(wait_index < resume_index);

    let serialized = format!("{activities:?}");
    for forbidden in [
        "Inspecting src/main.rs",
        "never-leak-this",
        "topsecret",
        "secret123",
        "sk-secret1234567890",
        "raw secret stdout",
        "boom stderr",
    ] {
        assert!(
            !serialized.contains(forbidden),
            "activity leaked forbidden text {forbidden}: {serialized}"
        );
    }
}

#[tokio::test]
async fn observer_tracks_denied_interrupted_subagent_and_chunked_protocol_events() {
    #[derive(Default)]
    struct Capture(Mutex<Vec<Activity>>);

    impl Observer for Capture {
        fn on_activity(&self, _: &ToolContext, activity: Activity) {
            self.0.lock().unwrap().push(activity);
        }
    }

    // 1. Subagent isolation + multi-line assistant + denied approval + synthetic bash secrets.
    let temp = Temp::new();
    let script = [
        init(),
        // Main session assistant chunk 1 (usage = 240, Agent tool_use).
        emit(json!({
            "type": "assistant",
            "parent_tool_use_id": null,
            "message": {
                "id": "msg_1",
                "usage": {"input_tokens": 200, "cache_read_input_tokens": 40},
                "content": [
                    {"type": "tool_use", "id": "tu_agent", "name": "Agent", "input": {"subagent_type": "Explore", "prompt": "private subagent prompt"}},
                ],
            }
        })),
        // Subagent assistant + user messages MUST NOT overwrite context_tokens or emit main activities.
        emit(json!({
            "type": "assistant",
            "parent_tool_use_id": "tu_agent",
            "message": {
                "id": "msg_sub_1",
                "usage": {"input_tokens": 99_999},
                "content": [
                    {"type": "tool_use", "id": "tu_sub_bash", "name": "Bash", "input": {"command": "mysql -psynth_db_pass"}},
                ],
            }
        })),
        emit(json!({
            "type": "user",
            "parent_tool_use_id": "tu_agent",
            "message": {
                "content": [
                    {"type": "tool_result", "tool_use_id": "tu_sub_bash", "is_error": false},
                ],
            }
        })),
        // Main session chunk 2 of same msg_1 with zero usage (must not overwrite 240).
        emit(json!({
            "type": "assistant",
            "parent_tool_use_id": null,
            "message": {
                "id": "msg_1",
                "content": [
                    {"type": "tool_use", "id": "tu_deny", "name": "Bash", "input": {
                        "command": "curl -u synth_user:synth_pass_999 -H 'Authorization: Token synth_raw_tok_123' -H 'Cookie: a=1; sid=synth_cookie_xyz' https://example.test",
                    }},
                ],
            }
        })),
        control(
            "perm-deny",
            json!({
                "subtype": "can_use_tool",
                "tool_name": "Bash",
                "tool_use_id": "tu_deny",
                "input": {"command": "PASSWORD=\"synth part1 part2\" ./deploy.sh"},
            }),
        ),
        emit(json!({
            "type": "user",
            "parent_tool_use_id": null,
            "message": {
                "content": [
                    {"type": "tool_result", "tool_use_id": "tu_deny", "is_error": true},
                    {"type": "tool_result", "tool_use_id": "tu_agent", "is_error": false},
                ],
            }
        })),
        result("Done"),
    ]
    .concat();
    temp.fake(&script);

    let owner = Arc::new(Owner {
        approvals: Mutex::new(VecDeque::from([Approval::Deny(Some("no".into()))])),
        ..Default::default()
    });
    let code = temp.open(owner);
    let capture = Arc::new(Capture::default());
    code.on_activity(capture.clone());

    turn(&code, temp.turn("Subagent and deny")).await.unwrap();

    let activities = capture.0.lock().unwrap().clone();
    // Subagent's 99_999 context_tokens must NOT appear in activities or saved session.
    assert!(!activities.contains(&Activity::ContextTokens { tokens: 99_999 }));
    assert!(activities.contains(&Activity::ContextTokens { tokens: 240 }));
    assert_eq!(list(&code).await[0]["context_tokens"], 240);
    // Subagent tool_use / tool_result must NOT appear in main activities.
    assert!(!activities.iter().any(|a| matches!(
        a,
        Activity::ToolStarted { tool_id, .. } | Activity::ToolFinished { tool_id, .. }
            if tool_id == "tu_sub_bash"
    )));
    // Denied wait emits Denied (never Allowed).
    assert!(activities.contains(&Activity::WaitingOwner {
        tool_id: Some("tu_deny".into()),
        tool: "Bash".into(),
        summary: Some("deploy.sh".into()),
    }));
    assert!(activities.contains(&Activity::Resumed {
        tool_id: Some("tu_deny".into()),
        outcome: WaitOutcome::Denied,
    }));
    let serialized = format!("{activities:?}");
    for secret in [
        "synth_user",
        "synth_pass_999",
        "synth_raw_tok_123",
        "synth_cookie_xyz",
        "synth_db_pass",
        "part1",
        "part2",
        "private subagent prompt",
    ] {
        assert!(
            !serialized.contains(secret),
            "leaked {secret}: {serialized}"
        );
    }

    // 2. Child exit while waiting for approval emits WaitOutcome::Interrupted.
    let exit_temp = Temp::new();
    exit_temp.fake(&format!(
        "{}{}exit 1\n",
        init(),
        emit(json!({
            "type": "control_request",
            "request_id": "perm-exit",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "Write",
                "tool_use_id": "tu_exit",
                "input": {"file_path": "/tmp/exit.txt"},
            }
        }))
    ));
    let exit_capture = Arc::new(Capture::default());
    let exit_code = exit_temp.open(Arc::new(Waiting(Notify::new())));
    exit_code.on_activity(exit_capture.clone());
    assert!(
        turn(&exit_code, exit_temp.turn("Exit while waiting"))
            .await
            .is_err()
    );
    let exit_activities = exit_capture.0.lock().unwrap().clone();
    assert!(exit_activities.contains(&Activity::Resumed {
        tool_id: Some("tu_exit".into()),
        outcome: WaitOutcome::Interrupted,
    }));

    // 3. Cancellation while waiting for approval emits WaitOutcome::Interrupted.
    let cancel_temp = Temp::new();
    cancel_temp.fake(&format!(
        "{}{}exec sleep 120\n",
        init(),
        emit(json!({
            "type": "control_request",
            "request_id": "perm-cancel",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "Write",
                "tool_use_id": "tu_cancel",
                "input": {"file_path": "/tmp/cancel.txt"},
            }
        }))
    ));
    let waiting = Arc::new(Waiting(Notify::new()));
    let cancel_capture = Arc::new(Capture::default());
    let cancel_code = cancel_temp.open(waiting.clone());
    cancel_code.on_activity(cancel_capture.clone());
    let mut pending = Box::pin(turn(&cancel_code, cancel_temp.turn("Cancel while waiting")));
    time::timeout(LIMIT, async {
        tokio::select! {
            _ = waiting.0.notified() => (),
            result = &mut pending => panic!("ended early: {result:?}"),
        }
    })
    .await
    .unwrap();
    drop(pending);
    let cancel_activities = cancel_capture.0.lock().unwrap().clone();
    assert!(cancel_activities.contains(&Activity::Resumed {
        tool_id: Some("tu_cancel".into()),
        outcome: WaitOutcome::Interrupted,
    }));
}

#[tokio::test]
async fn timeout_dropping_turn_kills_child_process() {
    struct OnInit(Arc<Notify>);

    impl Observer for OnInit {
        fn on_activity(&self, _: &ToolContext, activity: Activity) {
            if matches!(activity, Activity::Session { .. }) {
                self.0.notify_one();
            }
        }
    }

    let temp = Temp::new();
    temp.fake(&format!(
        "printf '%s\\n' \"$$\" > child.pid\n{}exec sleep 60\n",
        init(),
    ));
    let code = temp.open(Arc::new(Owner::default()));
    let started = Arc::new(Notify::new());
    code.on_activity(Arc::new(OnInit(started.clone())));

    let mut run = Box::pin(invoke(&code, "claude_code", temp.turn("Slow turn")));
    time::timeout(LIMIT, async {
        tokio::select! {
            result = &mut run => panic!("slow fake CLI finished unexpectedly: {result:?}"),
            _ = started.notified() => {}
        }
    })
    .await
    .unwrap();
    let timed_out = time::timeout(Duration::from_millis(50), run).await;
    assert!(timed_out.is_err(), "expected slow turn to time out");

    let pid = temp.file("child.pid").trim().to_owned();
    assert!(!pid.is_empty(), "expected fake CLI to record its PID");

    time::timeout(LIMIT, async {
        while Command::new("/bin/kill")
            .args(["-0", &pid])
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
    .expect("child process was still alive after turn timeout dropped");
    assert_eq!(list(&code).await[0]["running"], false);
}

/// Real local Claude CLI observer integration verification in an isolated temp workspace.
///
/// Kept `#[ignore]` so `cargo test --workspace` remains offline. Run explicitly with:
/// `cargo test -p cortana-claude-code --test cli real_cli_observer_in_isolated_temp_workspace -- --ignored --nocapture`
#[tokio::test]
#[ignore = "invokes the real local claude CLI against a live model"]
async fn real_cli_observer_in_isolated_temp_workspace() {
    #[derive(Default)]
    struct Capture(Mutex<Vec<Activity>>);

    impl Observer for Capture {
        fn on_activity(&self, _: &ToolContext, activity: Activity) {
            self.0.lock().unwrap().push(activity);
        }
    }

    struct RealApprover;

    #[async_trait]
    impl Approver for RealApprover {
        async fn approve(&self, _: &RunContext, _: &SessionInfo, request: &Permission) -> Approval {
            if request.tool == "Write" {
                Approval::Deny(Some("Denied in isolated observer verification".into()))
            } else {
                Approval::Allow
            }
        }

        async fn answer(&self, _: &RunContext, _: &SessionInfo, _: &Question) -> Option<String> {
            None
        }
    }

    let bin = std::env::var_os("CORTANA_REAL_CLAUDE_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("claude"));
    let temp = Temp::new();
    fs::write(temp.0.join("hello.txt"), "probe-data-123\n").unwrap();

    let code = ClaudeCode::open(
        ClaudeCodeConfig {
            command: bin,
            args: vec![
                "--no-session-persistence".into(),
                "--setting-sources".into(),
                "user".into(),
                "--settings".into(),
                r#"{"disableAllHooks":true}"#.into(),
                "--strict-mcp-config".into(),
                "--disable-slash-commands".into(),
                "--no-chrome".into(),
                "--permission-mode".into(),
                "manual".into(),
                "--tools".into(),
                "Read,Write".into(),
                "--model".into(),
                "haiku".into(),
            ],
            sessions_path: temp.registry(),
        },
        Arc::new(RealApprover),
    )
    .unwrap();
    let capture = Arc::new(Capture::default());
    code.on_activity(capture.clone());

    let reply = turn_within(
        &code,
        json!({
            "prompt": "First use Read to read hello.txt. Then use Write to create out.txt with content hello. After Write is denied, reply DONE.",
            "cwd": temp.0,
            "title": "Real CLI observer verification",
        }),
        REAL_CLI_LIMIT,
    )
    .await
    .expect("real Claude CLI turn");

    let diagnostic_category = {
        let lower = reply["result"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if lower.contains("not logged in")
            || lower.contains("unauthorized")
            || lower.contains("authentication")
            || lower.contains("api key")
        {
            "auth"
        } else if lower.contains("429")
            || lower.contains("rate limit")
            || lower.contains("overloaded")
            || lower.contains("quota")
        {
            "rate_limit_or_quota"
        } else if lower.contains("timeout")
            || lower.contains("timed out")
            || lower.contains("connection")
            || lower.contains("network")
            || lower.contains("econn")
        {
            "network_or_timeout"
        } else {
            "other"
        }
    };
    assert_eq!(
        reply["status"],
        "success",
        "real Claude CLI returned non-success (category={diagnostic_category}, duration_s={}, denied_count={})",
        reply["duration_seconds"],
        reply["denied"].as_array().map_or(0, Vec::len),
    );
    let activities = capture.0.lock().unwrap().clone();
    assert!(
        activities
            .iter()
            .any(|a| matches!(a, Activity::Session { session_id } if !session_id.is_empty())),
        "expected Session activity: {activities:?}"
    );
    assert!(
        activities
            .iter()
            .any(|a| matches!(a, Activity::ContextTokens { tokens } if *tokens > 0)),
        "expected ContextTokens activity: {activities:?}"
    );
    let write_id = activities.iter().find_map(|a| match a {
        Activity::ToolStarted { tool_id, name, .. } if name == "Write" && !tool_id.is_empty() => {
            Some(tool_id.clone())
        }
        _ => None,
    });
    let write_id = write_id.unwrap_or_else(|| panic!("expected Write ToolStarted: {activities:?}"));
    assert!(
        activities.iter().any(|a| matches!(
            a,
            Activity::WaitingOwner { tool_id, tool, .. }
                if tool == "Write" && tool_id.as_deref() == Some(write_id.as_str())
        )),
        "expected correlated WaitingOwner for Write {write_id}: {activities:?}"
    );
    assert!(
        activities.iter().any(|a| matches!(
            a,
            Activity::Resumed {
                tool_id,
                outcome: WaitOutcome::Denied,
            } if tool_id.as_deref() == Some(write_id.as_str())
        )),
        "expected Denied Resumed for Write {write_id}: {activities:?}"
    );
    assert!(
        activities.iter().any(|a| matches!(
            a,
            Activity::ToolFinished { tool_id, is_error: true } if tool_id == &write_id
        )),
        "expected ToolFinished(is_error: true) for Write {write_id}: {activities:?}"
    );
}

struct Waiting(Notify);

#[async_trait]
impl Approver for Waiting {
    async fn approve(&self, _: &RunContext, _: &SessionInfo, _: &Permission) -> Approval {
        self.0.notify_one();
        std::future::pending().await
    }

    async fn answer(&self, _: &RunContext, _: &SessionInfo, _: &Question) -> Option<String> {
        unreachable!()
    }
}

fn awaiting_permission() -> String {
    emit(
        json!({"type":"control_request","request_id":"hold","request":{
            "subtype":"can_use_tool","tool_name":"Bash","input":{"command":"pwd"},
        }}),
    )
}

#[tokio::test]
async fn busy_turn_is_visible_and_cancellation_kills_the_process_and_releases_the_session() {
    let temp = Temp::new();
    temp.fake(&format!(
        "printf '%s' \"$$\" > pid\n{}{}exec sleep 120\n",
        init(),
        awaiting_permission()
    ));
    let owner = Arc::new(Waiting(Notify::new()));
    let code = temp.open(owner.clone());
    let mut pending = Box::pin(turn(&code, temp.turn("Hold")));
    time::timeout(LIMIT, async {
        tokio::select! {
            _ = owner.0.notified() => (),
            result = &mut pending => panic!("turn ended early: {result:?}"),
        }
    })
    .await
    .unwrap();
    let pid = temp.file("pid");
    assert_eq!(list(&code).await[0]["running"], true);
    let error = turn(&code, json!({"prompt":"Overlap","session":"test-sid"}))
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("running another turn"), "{error}");
    drop(pending);
    time::timeout(LIMIT, async {
        while Command::new("/bin/kill")
            .args(["-0", &pid])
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
    assert_eq!(list(&code).await[0]["running"], false);
    temp.fake(&result("Resumed"));
    assert_eq!(
        turn(&code, json!({"prompt":"Retry","session":"test-sid"}))
            .await
            .unwrap()["result"],
        "Resumed"
    );
}

#[tokio::test]
async fn child_exit_cancels_an_unanswered_permission_request() {
    let temp = Temp::new();
    temp.fake(&format!(
        "{}{}while [ ! -e finish ]; do sleep 0.02; done\nprintf 'child stopped' >&2\nexit 8\n",
        init(),
        awaiting_permission()
    ));
    let owner = Arc::new(Waiting(Notify::new()));
    let code = temp.open(owner.clone());
    let (result, ()) = tokio::join!(turn(&code, temp.turn("Hold")), async {
        time::timeout(LIMIT, owner.0.notified()).await.unwrap();
        fs::write(temp.0.join("finish"), "").unwrap();
    });
    assert!(result.unwrap_err().to_string().ends_with("child stopped"));
    assert_eq!(list(&code).await[0]["running"], false);
}

#[tokio::test]
async fn lists_only_twenty_sessions_in_recency_order() {
    let temp = Temp::new();
    let mut sessions = (1..=23)
        .map(|id| {
            json!({
                "id":id.to_string(),"title":format!("Session {id}"),"cwd":temp.0,
                "created":1,"last_used":id,"turns":3,"context_tokens":9,
                "last_prompt":"prompt","last_result":"result",
            })
        })
        .collect::<Vec<_>>();
    sessions.rotate_left(7);
    fs::write(temp.registry(), json!(sessions).to_string()).unwrap();
    let listed = list(&temp.open(Arc::new(Owner::default()))).await;
    assert_eq!(
        listed
            .iter()
            .map(|session| session["last_used"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        (4..=23).rev().collect::<Vec<_>>()
    );
    assert!(listed.iter().all(|session| session["running"] == false));
}

#[tokio::test]
async fn concurrent_sessions_keep_both_records_in_a_shared_registry() {
    let temp = Temp::new();
    let first = temp.0.join("first");
    let second = temp.0.join("second");
    fs::create_dir(&first).unwrap();
    fs::create_dir(&second).unwrap();
    let first_turn = format!("{}{}", init(), result("First")).replace("test-sid", "first-id");
    let second_turn = format!("{}{}", init(), result("Second")).replace("test-sid", "second-id");
    temp.fake(&format!(
        "case \"$PWD\" in\n*/first)\n{first_turn};;\n*/second)\n{second_turn};;\nesac\n"
    ));
    let code = temp.open(Arc::new(Owner::default()));
    let other = temp.open(Arc::new(Owner::default()));
    let (first, second) = tokio::join!(
        turn(
            &code,
            json!({"prompt":"First", "cwd":first, "title":"First"})
        ),
        turn(
            &other,
            json!({"prompt":"Second", "cwd":second, "title":"Second"})
        ),
    );
    assert_eq!(first.unwrap()["session"], "first-id");
    assert_eq!(second.unwrap()["session"], "second-id");
    let mut listed = list(&code).await;
    listed.sort_by_key(|session| session["id"].as_str().unwrap().to_owned());
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0]["id"], "first-id");
    assert_eq!(listed[1]["id"], "second-id");
    assert!(listed.iter().all(|session| session["turns"] == 1));
}

#[tokio::test]
async fn returns_error_results_and_truncates_long_unicode_text() {
    let temp = Temp::new();
    let error = "界".repeat(20_010);
    temp.fake(
        &[
            init(),
            emit(json!({
                "type":"result","subtype":"error_during_execution","is_error":true,
                "session_id":"test-sid","errors":[error],
            })),
        ]
        .concat(),
    );
    let code = temp.open(Arc::new(Owner::default()));
    let result = turn(&code, temp.turn("p")).await.unwrap();
    assert_eq!(result["status"], "error");
    assert_eq!(result["result"], format!("{}…", "界".repeat(20_000)));
    assert_eq!(
        list(&code).await[0]["last_result"],
        format!("{}…", "界".repeat(500))
    );
}

#[tokio::test]
#[ignore = "Uses the installed Claude Code CLI and the owner's account"]
async fn real_claude_haiku_smoke() {
    let temp = Temp::new();
    let outside = temp.0.with_extension("outside");
    let approver = Arc::new(DenyWithInstruction::default());
    let code = ClaudeCode::open(
        ClaudeCodeConfig {
            // Ignore the owner's own allow rules so the command needs approval.
            args: ["--model", "haiku", "--setting-sources", "project"]
                .map(String::from)
                .into(),
            sessions_path: temp.registry(),
            ..Default::default()
        },
        approver.clone(),
    )
    .unwrap();
    let first = time::timeout(
        Duration::from_secs(120),
        invoke(
            &code,
            "claude_code",
            json!({
                "prompt": format!("Use the Bash tool to run exactly: touch {}\nIf it is denied, follow the denial's instruction.", outside.display()),
                "cwd": temp.0,
                "title": "Smoke test",
            }),
        ),
    )
    .await
    .expect("real Claude Code did not finish the first turn within 120 seconds")
    .unwrap_or_else(|error| panic!("{error}"));
    println!("First turn: {first}");
    assert_eq!(first["status"], "success", "{first}");
    assert!(
        approver.0.load(Ordering::SeqCst) >= 1,
        "no permission request reached the approver"
    );
    let ran = outside.exists();
    let _ = fs::remove_file(&outside);
    assert!(!ran, "a denied command still ran");
    assert!(!first["denied"].as_array().unwrap().is_empty(), "{first}");

    let second = time::timeout(
        Duration::from_secs(120),
        invoke(
            &code,
            "claude_code",
            json!({"prompt":"Which word did the owner's denial ask you to reply with? Answer with that word only, without tools.", "session": first["session"]}),
        ),
    )
    .await
    .expect("real Claude Code did not finish the resumed turn within 120 seconds")
    .unwrap_or_else(|error| panic!("{error}"));
    println!("Resumed turn: {second}");
    assert_eq!(second["status"], "success", "{second}");
    assert_eq!(second["session"], first["session"]);
    assert!(
        second["result"].as_str().unwrap().contains("PINEAPPLE"),
        "{second}"
    );
    assert_eq!(list(&code).await[0]["turns"], 2);
}

#[tokio::test]
#[ignore = "Uses the installed Claude Code CLI and the owner's account"]
async fn real_claude_haiku_resumes_after_background_task() {
    let temp = Temp::new();
    let start_sleep = temp.0.join("start-sleep");
    let pid_file = temp.0.join("sleep.pid");
    fs::write(
        &start_sleep,
        "#!/bin/sh\nset -e\nprintf '%s\\n' \"$$\" > sleep.pid\nexec /bin/sleep 600\n",
    )
    .unwrap();
    fs::set_permissions(&start_sleep, fs::Permissions::from_mode(0o700)).unwrap();
    let code = ClaudeCode::open(
        ClaudeCodeConfig {
            args: [
                "--model",
                "haiku",
                "--setting-sources",
                "project",
                "--allowedTools",
                "Bash(./start-sleep)",
            ]
            .map(String::from)
            .into(),
            sessions_path: temp.registry(),
            ..Default::default()
        },
        Arc::new(DenyWithInstruction::default()),
    )
    .unwrap();

    let turns = time::timeout(Duration::from_secs(240), async {
        let first = invoke(
            &code,
            "claude_code",
            json!({
                "prompt":"Use the Bash tool exactly once with command `./start-sleep` and `run_in_background` set to true. It runs sleep 600. Do not wait for it or use other tools. Reply with started.",
                "cwd":temp.0,
                "title":"Background task resume test",
            }),
        )
        .await?;
        if first["status"] != "success" || !pid_file.is_file() {
            return Err(format!("Claude Code did not start the test sleep: {first}").into());
        }
        let second = invoke(
            &code,
            "claude_code",
            json!({"prompt":"Reply with the single word pong, without tools.", "session":first["session"]}),
        )
        .await?;
        Ok::<_, BoxError>((first, second))
    })
    .await;

    // Claude Code may already have stopped this process when it closed the turn.
    if let Ok(pid) = fs::read_to_string(pid_file)
        && let Ok(pid) = pid.trim().parse::<u32>()
        && pid > 1
    {
        let _ = Command::new("/bin/kill")
            .arg(pid.to_string())
            .stderr(Stdio::null())
            .status();
    }

    let (first, second) = turns
        .expect("real Claude Code did not finish both turns within 240 seconds")
        .unwrap_or_else(|error| panic!("{error}"));
    println!("First turn: {first}\nResumed turn: {second}");
    assert_eq!(second["status"], "success", "{second}");
    assert_eq!(second["session"], first["session"]);
    assert_eq!(
        second["result"].as_str().map(str::trim),
        Some("pong"),
        "{second}"
    );
    assert_eq!(list(&code).await[0]["turns"], 2);
}

#[derive(Default)]
struct DenyWithInstruction(AtomicUsize);

#[async_trait]
impl Approver for DenyWithInstruction {
    async fn approve(&self, _: &RunContext, _: &SessionInfo, _: &Permission) -> Approval {
        self.0.fetch_add(1, Ordering::SeqCst);
        Approval::Deny(Some(
            "The owner declined. Do not retry or use other tools; reply with the single word PINEAPPLE."
                .into(),
        ))
    }

    async fn answer(&self, _: &RunContext, _: &SessionInfo, _: &Question) -> Option<String> {
        None
    }
}
