use std::{
    hash::{BuildHasher, RandomState},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use cortana_core::{BoxError, RunContext};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    task::JoinSet,
    time,
};

use crate::{
    Approval, ClaudeCode, Permission, Question, Request, SessionInfo,
    registry::{Flight, Registry, Session, now},
    truncate,
};

const EXIT_GRACE: Duration = Duration::from_secs(2);
const STDERR_TAIL: usize = 4096;

struct Turn {
    flight: Option<Arc<Flight>>,
    session: Session,
}

impl Turn {
    async fn prepare(
        registry: &Registry,
        id: Option<String>,
        cwd: Option<PathBuf>,
        title: Option<String>,
        prompt: &str,
    ) -> Result<Self, BoxError> {
        let title = title.as_deref().map(str::trim);
        if title == Some("") {
            return Err("title must be nonempty".into());
        }
        let (flight, mut session) = if let Some(id) = id {
            if cwd.is_some() {
                return Err("cwd is only allowed when starting a new Claude Code session".into());
            }
            let flight = registry.start(&id)?;
            let mut session = registry.get(&id).await?;
            if let Some(title) = title {
                session.info.title = title.to_owned();
            }
            (Some(flight), session)
        } else {
            let cwd = cwd
                .filter(|path| path.is_absolute() && path.is_dir())
                .ok_or("cwd must be an absolute path to an existing directory")?;
            let title = title.ok_or("title is required for a new Claude Code session")?;
            let session = Session {
                info: SessionInfo {
                    id: String::new(),
                    title: title.to_owned(),
                    cwd,
                },
                created: 0,
                last_used: 0,
                turns: 0,
                context_tokens: 0,
                last_prompt: String::new(),
                last_result: String::new(),
            };
            (None, session)
        };
        session.last_prompt = truncate(prompt, 300);
        Ok(Self { flight, session })
    }

    async fn identify(&mut self, registry: &Registry, id: &str) -> Result<(), BoxError> {
        if self.flight.is_some() {
            if self.session.info.id != id {
                return Err(format!(
                    "Claude Code reported session {id} while running session {}",
                    self.session.info.id
                )
                .into());
            }
            return Ok(());
        }
        let flight = registry.start(id)?;
        let now = now();
        self.session.info.id = id.to_owned();
        self.session.created = now;
        self.session.last_used = now;
        self.flight = Some(flight.clone());
        registry.save(&flight, self.session.clone(), 0).await
    }
}

#[derive(Deserialize)]
struct ResultMessage {
    subtype: String,
    session_id: Option<String>,
    result: Option<String>,
    #[serde(default)]
    errors: Vec<String>,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    total_cost_usd: f64,
    #[serde(default)]
    permission_denials: Vec<Denial>,
}

#[derive(Deserialize)]
struct Denial {
    tool_name: String,
    tool_input: Value,
}

impl ClaudeCode {
    pub(super) async fn turn(
        &self,
        run: &RunContext,
        request: Request,
    ) -> Result<String, BoxError> {
        let Request {
            prompt,
            session,
            cwd,
            title,
        } = request;
        if prompt.trim().is_empty() {
            return Err("prompt must be nonempty".into());
        }
        let registry = &self.0.sessions;
        let mut turn = Turn::prepare(registry, session, cwd, title, &prompt).await?;
        let info = &turn.session.info;
        let mut command = Command::new(&self.0.command);
        command.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-prompt-tool",
            "stdio",
        ]);
        if turn.flight.is_some() {
            command.arg("--resume").arg(&info.id);
        } else {
            command.arg("--name").arg(&info.title);
        }
        let mut child = command
            .args(&self.0.args)
            .current_dir(&info.cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                format!(
                    "Could not start Claude Code ({}): {error}",
                    self.0.command.display()
                )
            })?;
        let mut stderr = JoinSet::new();
        stderr.spawn(stderr_tail(child.stderr.take().expect("piped stderr")));
        // Exchanging messages owns stdin. Returning closes it before waiting for exit.
        let exchange = self.exchange(run, &mut turn, &prompt, &mut child).await;
        let exit = match time::timeout(EXIT_GRACE, child.wait()).await {
            Ok(exit) => exit?,
            Err(_) => {
                child.kill().await?;
                child.wait().await?
            }
        };
        let result = match exchange {
            Ok(Some(result)) => result,
            other => {
                let detail = other
                    .err()
                    .map_or_else(String::new, |error| format!(": {error}"));
                let tail = match time::timeout(EXIT_GRACE, stderr.join_next()).await {
                    Ok(Some(Ok(tail))) if !tail.trim().is_empty() => format!("\n{}", tail.trim()),
                    _ => String::new(),
                };
                return Err(
                    format!("Claude Code exited without a result ({exit}){detail}{tail}").into(),
                );
            }
        };
        if let Some(id) = result.session_id.as_deref().filter(|id| !id.is_empty()) {
            turn.identify(registry, id).await?;
        }
        let flight = turn
            .flight
            .ok_or("Claude Code did not report a session ID")?;
        let mut session = turn.session;
        let status = if result.is_error || result.subtype != "success" {
            "error"
        } else {
            "success"
        };
        let text = result.result.unwrap_or_else(|| result.errors.join("\n"));
        session.last_used = now();
        session.last_result = truncate(&text, 500);
        let denied = result.permission_denials.into_iter().map(|denial| {
            json!({"tool":denial.tool_name, "input":truncate(&denial.tool_input.to_string(), 300)})
        }).collect::<Vec<_>>();
        let reply = json!({
            "session": session.info.id, "title": session.info.title, "cwd": session.info.cwd,
            "status": status, "result": truncate(&text, 20_000),
            "duration_seconds": result.duration_ms as f64 / 1000.0, "cost_usd": result.total_cost_usd,
            "denied": denied,
        });
        registry.save(&flight, session, 1).await?;
        Ok(reply.to_string())
    }

    async fn exchange(
        &self,
        run: &RunContext,
        turn: &mut Turn,
        prompt: &str,
        child: &mut Child,
    ) -> Result<Option<ResultMessage>, BoxError> {
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let uuid = message_uuid();
        write_line(
            &mut stdin,
            json!({
                "type":"control_request", "request_id":"init", "request":{"subtype":"initialize"}
            }),
        )
        .await?;
        write_line(
            &mut stdin,
            json!({
                "type":"user", "message":{"role":"user", "content":prompt},
                "parent_tool_use_id":null, "session_id":"", "uuid":uuid,
            }),
        )
        .await?;

        let mut lines = BufReader::new(stdout).lines();
        while let Some(line) = lines.next_line().await? {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match message["type"].as_str() {
                Some("system") if message["subtype"] == "init" => {
                    if let Some(id) = message["session_id"].as_str().filter(|id| !id.is_empty()) {
                        turn.identify(&self.0.sessions, id).await?;
                    }
                }
                Some("assistant") => {
                    let usage = &message["message"]["usage"];
                    turn.session.context_tokens = [
                        "input_tokens",
                        "cache_creation_input_tokens",
                        "cache_read_input_tokens",
                    ]
                    .into_iter()
                    .fold(0_u64, |total, key| {
                        total.saturating_add(usage[key].as_u64().unwrap_or(0))
                    });
                }
                Some("control_request") => {
                    let id = message["request_id"]
                        .as_str()
                        .ok_or("Claude Code control request has no ID")?;
                    let request = &message["request"];
                    let response = if request["subtype"] == "can_use_tool" {
                        let response = if turn.flight.is_some() {
                            tokio::select! {
                                _ = child.wait() => return Ok(None),
                                response = self.permission(run, &turn.session.info, request) => response,
                            }
                        } else {
                            deny("Claude Code has not reported its session ID.")
                        };
                        json!({"subtype":"success", "request_id":id, "response":response})
                    } else {
                        json!({"subtype":"error", "request_id":id, "error":"unsupported"})
                    };
                    write_line(
                        &mut stdin,
                        json!({"type":"control_response", "response":response}),
                    )
                    .await?;
                }
                Some("result") if message.get("origin").is_none() => {
                    let user_message_uuid = message.get("user_message_uuid");
                    let user_message_uuids = message.get("user_message_uuids");
                    // Older CLIs omit both correlation fields.
                    if (user_message_uuid.is_none() && user_message_uuids.is_none())
                        || user_message_uuid.and_then(Value::as_str) == Some(uuid.as_str())
                        || user_message_uuids
                            .and_then(Value::as_array)
                            .is_some_and(|ids| ids.iter().any(|id| id == uuid.as_str()))
                    {
                        return Ok(Some(serde_json::from_value(message)?));
                    }
                }
                _ => (),
            }
        }
        Ok(None)
    }

    async fn permission(&self, run: &RunContext, session: &SessionInfo, request: &Value) -> Value {
        let Some(tool) = request["tool_name"].as_str() else {
            return deny("Claude Code did not specify the requested tool.");
        };
        let input = request["input"].clone();
        if tool == "AskUserQuestion" {
            return self.questions(run, session, input).await;
        }
        let suggestions = request["permission_suggestions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|suggestion| {
                matches!(
                    suggestion["type"].as_str(),
                    Some("addRules" | "addDirectories")
                )
            })
            .collect::<Vec<_>>();
        let permission = Permission {
            tool: tool.to_owned(),
            input,
            description: request["description"].as_str().map(str::to_owned),
            blocked_path: request["blocked_path"].as_str().map(str::to_owned),
            can_always: !suggestions.is_empty(),
        };
        match self.0.approver.approve(run, session, &permission).await {
            Approval::AllowAlways if permission.can_always => json!({
                "behavior":"allow", "updatedInput":permission.input, "updatedPermissions":suggestions
            }),
            Approval::Allow | Approval::AllowAlways => {
                json!({"behavior":"allow", "updatedInput":permission.input})
            }
            Approval::Deny(reason) => deny(
                reason
                    .as_deref()
                    .unwrap_or("The owner denied this request."),
            ),
        }
    }

    async fn questions(&self, run: &RunContext, session: &SessionInfo, mut input: Value) -> Value {
        let Ok(questions) = serde_json::from_value::<Vec<Question>>(input["questions"].clone())
        else {
            return deny("Claude Code provided invalid questions.");
        };
        let mut answers = Map::new();
        for question in questions {
            let Some(answer) = self.0.approver.answer(run, session, &question).await else {
                return deny("The owner skipped this question or could not receive it.");
            };
            answers.insert(question.question, Value::String(answer));
        }
        input["answers"] = Value::Object(answers);
        json!({"behavior":"allow", "updatedInput":input})
    }
}

/// A random version 4 UUID that ties a turn's result to the prompt it answers.
fn message_uuid() -> String {
    let state = RandomState::new();
    let bits = (u128::from(state.hash_one(0_u8)) << 64) | u128::from(state.hash_one(1_u8));
    let bits = (bits & !(0xf << 76)) | (0x4 << 76); // Version 4.
    let bits = (bits & !(0b11 << 62)) | (0b10 << 62); // RFC 9562 variant.
    let hex = format!("{bits:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn deny(message: &str) -> Value {
    json!({"behavior":"deny", "message":message})
}

async fn write_line(stdin: &mut ChildStdin, message: Value) -> std::io::Result<()> {
    let mut line = message.to_string();
    line.push('\n');
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await
}

async fn stderr_tail(mut stderr: tokio::process::ChildStderr) -> String {
    let mut tail = Vec::new();
    let mut buffer = [0; STDERR_TAIL];
    while let Ok(size @ 1..) = stderr.read(&mut buffer).await {
        let extra = (tail.len() + size).saturating_sub(STDERR_TAIL);
        tail.drain(..extra);
        tail.extend_from_slice(&buffer[..size]);
    }
    String::from_utf8_lossy(&tail).into_owned()
}
