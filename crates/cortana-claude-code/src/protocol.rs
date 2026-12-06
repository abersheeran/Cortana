use std::{
    hash::{BuildHasher, RandomState},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use cortana_core::{BoxError, RunContext, ToolContext};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    task::JoinSet,
    time,
};

use crate::{
    Activity, Approval, ClaudeCode, Permission, Question, Request, SessionInfo, WaitOutcome,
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
    fn emit(&self, ctx: &ToolContext, activity: Activity) {
        if let Some(observer) = self.0.observer.get() {
            observer.on_activity(ctx, activity);
        }
    }

    pub(super) async fn turn(
        &self,
        ctx: &ToolContext,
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
            self.emit(
                ctx,
                Activity::Session {
                    session_id: info.id.clone(),
                },
            );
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
        let exchange = self.exchange(ctx, &mut turn, &prompt, &mut child).await;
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
        ctx: &ToolContext,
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
                        self.emit(
                            ctx,
                            Activity::Session {
                                session_id: id.to_owned(),
                            },
                        );
                    }
                }
                Some("assistant") => {
                    if !is_subagent_message(&message) {
                        let usage = &message["message"]["usage"];
                        let tokens = [
                            "input_tokens",
                            "cache_creation_input_tokens",
                            "cache_read_input_tokens",
                        ]
                        .into_iter()
                        .fold(0_u64, |total, key| {
                            total.saturating_add(usage[key].as_u64().unwrap_or(0))
                        });
                        if tokens > 0 {
                            turn.session.context_tokens = tokens;
                            self.emit(ctx, Activity::ContextTokens { tokens });
                        }
                        self.observe_assistant(ctx, &message["message"]["content"]);
                    }
                }
                Some("user") => {
                    if !is_subagent_message(&message) {
                        self.observe_user(ctx, &message["message"]["content"]);
                    }
                }
                Some("control_request") => {
                    let id = message["request_id"]
                        .as_str()
                        .ok_or("Claude Code control request has no ID")?;
                    let request = &message["request"];
                    let response = if request["subtype"] == "can_use_tool" {
                        let response = if turn.flight.is_some() {
                            let tool = request["tool_name"].as_str().unwrap_or("tool");
                            let tool_id = request
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .filter(|id| !id.is_empty())
                                .map(str::to_owned);
                            let summary = summarize_tool_input(tool, &request["input"]);
                            let mut wait = OwnerWaitGuard::enter(self, ctx, tool_id, tool, summary);
                            let response = tokio::select! {
                                _ = child.wait() => return Ok(None),
                                response = self.permission(&ctx.run, &turn.session.info, request) => response,
                            };
                            let outcome = if response["behavior"] == "allow" {
                                WaitOutcome::Allowed
                            } else {
                                WaitOutcome::Denied
                            };
                            wait.finish(outcome);
                            response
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

    fn observe_assistant(&self, ctx: &ToolContext, content: &Value) {
        if self.0.observer.get().is_none() {
            return;
        }
        let Some(blocks) = content.as_array() else {
            return;
        };
        for block in blocks {
            if block["type"] == "tool_use"
                && let Some(name) = block["name"].as_str().filter(|name| !name.is_empty())
            {
                let tool_id = block["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .unwrap_or("")
                    .to_owned();
                let summary = summarize_tool_input(name, &block["input"]);
                self.emit(
                    ctx,
                    Activity::ToolStarted {
                        tool_id,
                        name: name.to_owned(),
                        summary,
                    },
                );
            }
        }
    }

    fn observe_user(&self, ctx: &ToolContext, content: &Value) {
        if self.0.observer.get().is_none() {
            return;
        }
        let Some(blocks) = content.as_array() else {
            return;
        };
        for block in blocks {
            if block["type"] == "tool_result"
                && let Some(tool_id) = block["tool_use_id"].as_str().filter(|id| !id.is_empty())
            {
                let is_error = block["is_error"].as_bool().unwrap_or(false);
                self.emit(
                    ctx,
                    Activity::ToolFinished {
                        tool_id: tool_id.to_owned(),
                        is_error,
                    },
                );
            }
        }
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

fn is_subagent_message(message: &Value) -> bool {
    message
        .get("parent_tool_use_id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
}

struct OwnerWaitGuard<'a> {
    code: &'a ClaudeCode,
    ctx: &'a ToolContext,
    tool_id: Option<String>,
    outcome: Option<WaitOutcome>,
}

impl<'a> OwnerWaitGuard<'a> {
    fn enter(
        code: &'a ClaudeCode,
        ctx: &'a ToolContext,
        tool_id: Option<String>,
        tool: &str,
        summary: Option<String>,
    ) -> Self {
        code.emit(
            ctx,
            Activity::WaitingOwner {
                tool_id: tool_id.clone(),
                tool: tool.to_owned(),
                summary,
            },
        );
        Self {
            code,
            ctx,
            tool_id,
            outcome: Some(WaitOutcome::Interrupted),
        }
    }

    fn finish(&mut self, outcome: WaitOutcome) {
        self.outcome = Some(outcome);
    }
}

impl Drop for OwnerWaitGuard<'_> {
    fn drop(&mut self) {
        if let Some(outcome) = self.outcome.take() {
            self.code.emit(
                self.ctx,
                Activity::Resumed {
                    tool_id: self.tool_id.take(),
                    outcome,
                },
            );
        }
    }
}

/// Extract a minimal, allowlist-only summary for a Claude Code internal tool call.
///
/// Never exposes file contents, edit diffs, raw shell flags/arguments, free-text prompts,
/// URL userinfo/paths/queries, or credentials.
fn summarize_tool_input(tool: &str, input: &Value) -> Option<String> {
    let str_field = |key: &str| {
        input
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let raw = match tool {
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => str_field("file_path")
            .or_else(|| str_field("notebook_path"))
            .or_else(|| str_field("path"))
            .and_then(sanitize_path),
        "Glob" => str_field("path")
            .and_then(sanitize_path)
            .or_else(|| str_field("pattern").and_then(sanitize_glob_pattern)),
        "Grep" => str_field("path").and_then(sanitize_path),
        "Bash" => str_field("command").and_then(summarize_shell_command),
        "WebFetch" => str_field("url").and_then(origin_only_url),
        "WebSearch" | "AskUserQuestion" => None,
        "Task" | "Agent" => str_field("subagent_type").and_then(sanitize_identifier),
        _ => str_field("file_path").and_then(sanitize_path),
    }?;
    (!raw.is_empty()).then_some(raw)
}

fn sanitize_path(path: &str) -> Option<String> {
    if path.chars().any(char::is_control) {
        return None;
    }
    let cleaned = path.trim();
    if cleaned.is_empty() || cleaned.contains("://") || cleaned.contains(['=', '?', '#']) {
        return None;
    }
    Some(truncate(cleaned, 120))
}

fn sanitize_glob_pattern(pattern: &str) -> Option<String> {
    let trimmed = pattern.trim();
    if trimmed.is_empty()
        || trimmed.len() > 80
        || trimmed.chars().any(|ch| {
            ch.is_control() || ch.is_whitespace() || matches!(ch, '=' | ':' | '@' | '"' | '\'')
        })
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn sanitize_identifier(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.len() > 40
        || !trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// Extract ONLY `scheme://host[:port]` from an HTTP(S) URL, dropping userinfo, path, query, and
/// fragment.
///
/// Non-HTTP(S) schemes, malformed authorities (such as `https://user:synth-pass/x`), invalid ports,
/// and non-host labels are rejected so embedded credentials or custom URI authorities are never
/// disclosed.
pub fn origin_only_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty()
        || authority
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if host_port.is_empty() || host_port.contains('@') {
        return None;
    }
    let normalized = parse_host_port(host_port)?;
    Some(truncate(&format!("{scheme}://{normalized}"), 100))
}

fn parse_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || raw.len() > 5 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = raw.parse::<u16>().ok()?;
    (port > 0).then_some(port)
}

fn is_valid_dns_or_ipv4_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    if !host.contains('.') {
        return false;
    }
    let mut last_label = "";
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        let bytes = label.as_bytes();
        if !bytes[0].is_ascii_alphanumeric()
            || !bytes[bytes.len() - 1].is_ascii_alphanumeric()
            || !bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        {
            return false;
        }
        last_label = label;
    }
    // Reject numeric-only dotted strings that failed IPv4 parsing (e.g. `999.999`).
    last_label.bytes().any(|b| b.is_ascii_alphabetic())
}

fn parse_host_port(host_port: &str) -> Option<String> {
    if let Some(rest) = host_port.strip_prefix('[') {
        let (addr_str, after) = rest.split_once(']')?;
        let addr: std::net::Ipv6Addr = addr_str.parse().ok()?;
        return if after.is_empty() {
            Some(format!("[{addr}]"))
        } else {
            let port = parse_port(after.strip_prefix(':')?)?;
            Some(format!("[{addr}]:{port}"))
        };
    }
    if host_port.contains(['[', ']']) {
        return None;
    }
    let (host, port) = match host_port.split_once(':') {
        Some((host, port_str)) => (host, Some(parse_port(port_str)?)),
        None => (host_port, None),
    };
    if !is_valid_dns_or_ipv4_host(host) {
        return None;
    }
    let host = host.to_ascii_lowercase();
    Some(match port {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

struct ShellToken {
    value: String,
    is_assignment: bool,
}

/// Tokenize ONLY the leading simple command up to the first unquoted shell operator.
///
/// Respects single/double quotes and backslash escapes so `PASSWORD="a b" ./run.sh` parses
/// `PASSWORD="a b"` as a single assignment token rather than leaking `"b"` as a command.
fn leading_shell_tokens(command: &str) -> Vec<ShellToken> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut unquoted_eq = false;
    let mut prefix_before_eq = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();

    let flush = |tokens: &mut Vec<ShellToken>,
                 current: &mut String,
                 in_token: &mut bool,
                 unquoted_eq: &mut bool,
                 prefix: &mut String| {
        if *in_token {
            let is_assignment = *unquoted_eq && is_shell_var_name(prefix);
            tokens.push(ShellToken {
                value: std::mem::take(current),
                is_assignment,
            });
            *in_token = false;
            *unquoted_eq = false;
            prefix.clear();
        }
    };

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => match ch {
                '"' => quote = None,
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                }
                '`' => break,
                '$' if chars.peek() == Some(&'(') => break,
                _ => current.push(ch),
            },
            None => match ch {
                '\'' | '"' => {
                    in_token = true;
                    quote = Some(ch);
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        in_token = true;
                        current.push(next);
                    }
                }
                ' ' | '\t' => {
                    flush(
                        &mut tokens,
                        &mut current,
                        &mut in_token,
                        &mut unquoted_eq,
                        &mut prefix_before_eq,
                    );
                    if tokens.len() >= 32 {
                        break;
                    }
                }
                '|' | '&' | ';' | '\n' | '\r' | '<' | '>' | '(' | ')' | '`' => break,
                '$' if chars.peek() == Some(&'(') => break,
                '=' => {
                    in_token = true;
                    if !unquoted_eq {
                        unquoted_eq = true;
                        prefix_before_eq.clone_from(&current);
                    }
                    current.push(ch);
                }
                _ => {
                    in_token = true;
                    current.push(ch);
                }
            },
            Some(_) => unreachable!(),
        }
    }
    flush(
        &mut tokens,
        &mut current,
        &mut in_token,
        &mut unquoted_eq,
        &mut prefix_before_eq,
    );
    tokens
}

fn is_shell_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(ch) if ch.is_ascii_alphabetic() || ch == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn safe_executable_name(token: &str) -> Option<&str> {
    if token.is_empty()
        || token.starts_with('-')
        || token.contains(['=', ':', '@', '?', '#', ' '])
        || token.chars().any(char::is_control)
    {
        return None;
    }
    let base = token.rsplit('/').next().unwrap_or(token);
    if base.is_empty()
        || base.len() > 40
        || base.starts_with('.')
        || !base.chars().any(|ch| ch.is_ascii_alphabetic())
        || !base
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+'))
    {
        return None;
    }
    Some(base)
}

enum WrapperFlag {
    /// Known option consuming no following token (including `--opt=val` or `-oVAL` forms).
    NoValue,
    /// Known option consuming the next token as its value.
    TakesValue,
    /// Option that turns the wrapper itself into a query (`command -v`/`-V`).
    StopAsSelf,
    /// Unrecognized option whose arity is unknown — fail closed rather than guessing.
    Unknown,
}

fn classify_short_cluster(short: &str, no_value: &[char], takes_value: &[char]) -> WrapperFlag {
    if short.is_empty() {
        return WrapperFlag::Unknown;
    }
    let mut chars = short.chars();
    while let Some(ch) = chars.next() {
        if no_value.contains(&ch) {
            continue;
        }
        if takes_value.contains(&ch) {
            return if chars.next().is_none() {
                WrapperFlag::TakesValue
            } else {
                // Remaining characters in the same token are the option's attached value.
                WrapperFlag::NoValue
            };
        }
        return WrapperFlag::Unknown;
    }
    WrapperFlag::NoValue
}

fn classify_wrapper_flag(wrapper: &str, flag: &str) -> WrapperFlag {
    match wrapper {
        "env" => {
            // `-S` / `--split-string` embeds the command inside its argument and turns all
            // remaining tokens into positional arguments to that command, and `-0`/`--null` cannot
            // run a command; both intentionally fall into `Unknown` (fail closed).
            if let Some(long) = flag.strip_prefix("--") {
                if matches!(long, "ignore-environment" | "debug")
                    || [
                        "unset=",
                        "chdir=",
                        "argv0=",
                        "block-signal=",
                        "default-signal=",
                        "ignore-signal=",
                    ]
                    .iter()
                    .any(|prefix| long.starts_with(prefix))
                {
                    WrapperFlag::NoValue
                } else if matches!(long, "unset" | "chdir" | "argv0") {
                    WrapperFlag::TakesValue
                } else {
                    WrapperFlag::Unknown
                }
            } else if let Some(short) = flag.strip_prefix('-') {
                classify_short_cluster(short, &['i', 'v'], &['u', 'C', 'P', 'a'])
            } else {
                WrapperFlag::Unknown
            }
        }
        "command" => {
            if flag.starts_with("--") {
                WrapperFlag::Unknown
            } else if let Some(short) = flag.strip_prefix('-') {
                if short.is_empty() || !short.chars().all(|ch| matches!(ch, 'p' | 'v' | 'V')) {
                    WrapperFlag::Unknown
                } else if short.chars().any(|ch| matches!(ch, 'v' | 'V')) {
                    WrapperFlag::StopAsSelf
                } else {
                    WrapperFlag::NoValue
                }
            } else {
                WrapperFlag::Unknown
            }
        }
        "nice" => {
            if flag == "--adjustment" || flag == "-n" {
                WrapperFlag::TakesValue
            } else if flag.starts_with("--adjustment=") {
                WrapperFlag::NoValue
            } else if let Some(val) = flag.strip_prefix("-n") {
                let digits = val.strip_prefix(['+', '-']).unwrap_or(val);
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    WrapperFlag::NoValue
                } else {
                    WrapperFlag::Unknown
                }
            } else if let Some(rest) = flag.strip_prefix("--").or_else(|| flag.strip_prefix('-')) {
                if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                    WrapperFlag::NoValue
                } else {
                    WrapperFlag::Unknown
                }
            } else {
                WrapperFlag::Unknown
            }
        }
        "time" => {
            if let Some(long) = flag.strip_prefix("--") {
                if matches!(long, "portability" | "verbose" | "append" | "quiet")
                    || long.starts_with("output=")
                    || long.starts_with("format=")
                {
                    WrapperFlag::NoValue
                } else if matches!(long, "output" | "format") {
                    WrapperFlag::TakesValue
                } else {
                    WrapperFlag::Unknown
                }
            } else if let Some(short) = flag.strip_prefix('-') {
                classify_short_cluster(short, &['p', 'l', 'v', 'a', 'q', 'h'], &['o', 'f'])
            } else {
                WrapperFlag::Unknown
            }
        }
        _ => WrapperFlag::Unknown,
    }
}

fn allowlisted_subcommand(exe: &str, token: &str) -> Option<&'static str> {
    let allowed: &[&str] = match exe {
        "cargo" => &[
            "audit", "bench", "build", "check", "clean", "clippy", "doc", "fetch", "fmt",
            "install", "metadata", "nextest", "package", "publish", "run", "test", "tree",
            "update",
        ],
        "git" => &[
            "add",
            "blame",
            "branch",
            "checkout",
            "clone",
            "commit",
            "diff",
            "fetch",
            "grep",
            "init",
            "log",
            "ls-files",
            "merge",
            "pull",
            "push",
            "rebase",
            "reset",
            "restore",
            "rev-parse",
            "show",
            "stash",
            "status",
            "switch",
            "tag",
            "worktree",
        ],
        "npm" | "pnpm" | "yarn" | "bun" => &[
            "audit",
            "build",
            "check",
            "ci",
            "dev",
            "exec",
            "install",
            "lint",
            "list",
            "outdated",
            "pack",
            "run",
            "start",
            "test",
            "typecheck",
        ],
        "go" => &[
            "build", "doc", "env", "fmt", "generate", "list", "mod", "run", "test", "tool", "vet",
        ],
        "docker" => &[
            "build", "compose", "exec", "images", "inspect", "logs", "network", "ps", "pull",
            "push", "restart", "rm", "rmi", "run", "start", "stats", "stop", "volume",
        ],
        "kubectl" => &[
            "apply",
            "config",
            "delete",
            "describe",
            "diff",
            "get",
            "logs",
            "port-forward",
            "rollout",
            "status",
            "top",
            "version",
        ],
        "gh" => &[
            "api", "auth", "issue", "pr", "release", "repo", "run", "search", "status", "workflow",
        ],
        "rustup" => &[
            "component",
            "run",
            "show",
            "target",
            "toolchain",
            "update",
            "which",
        ],
        "pip" | "pip3" => &[
            "check",
            "download",
            "freeze",
            "install",
            "list",
            "show",
            "uninstall",
            "wheel",
        ],
        "uv" => &[
            "build", "lock", "pip", "publish", "python", "run", "sync", "tool", "tree", "venv",
        ],
        "brew" => &[
            "doctor",
            "info",
            "install",
            "list",
            "outdated",
            "search",
            "services",
            "uninstall",
            "update",
            "upgrade",
        ],
        _ => return None,
    };
    allowed
        .iter()
        .copied()
        .find(|&candidate| candidate == token)
}

fn allowlisted_script_name(token: &str) -> Option<&'static str> {
    const ALLOWED: &[&str] = &[
        "build",
        "check",
        "clean",
        "dev",
        "e2e",
        "fmt",
        "format",
        "lint",
        "preview",
        "start",
        "test",
        "test:e2e",
        "test:real",
        "test:unit",
        "typecheck",
        "verify",
    ];
    ALLOWED
        .iter()
        .copied()
        .find(|&candidate| candidate == token)
}

/// Return a minimal, allowlist-only summary of a shell command.
///
/// Emits ONLY the executable basename and, for allowlisted developer tools without preceding
/// flags, a statically allowlisted subcommand (plus a statically allowlisted script name after
/// `npm/pnpm/yarn/bun run`). Leading assignments, transparent wrapper flags (including value-taking
/// flags such as `env -u VAR`), and arbitrary arguments are never emitted.
pub fn summarize_shell_command(command: &str) -> Option<String> {
    let tokens = leading_shell_tokens(command);
    let mut i = 0;
    while i < tokens.len() && tokens[i].is_assignment {
        i += 1;
    }
    // Skip transparent wrappers without leaking their flags, flag values, or assignments.
    while i < tokens.len() {
        let base = safe_executable_name(&tokens[i].value)?;
        if matches!(
            base,
            "env" | "command" | "builtin" | "nohup" | "time" | "nice"
        ) {
            let mut j = i + 1;
            while j < tokens.len() {
                if tokens[j].is_assignment {
                    if base == "env" {
                        j += 1;
                        continue;
                    }
                    break;
                }
                let flag = tokens[j].value.as_str();
                if flag == "--" {
                    j += 1;
                    break;
                }
                if !flag.starts_with('-') || flag == "-" {
                    break;
                }
                match classify_wrapper_flag(base, flag) {
                    WrapperFlag::NoValue => j += 1,
                    WrapperFlag::TakesValue => {
                        if j + 1 >= tokens.len() {
                            return None;
                        }
                        j += 2;
                    }
                    WrapperFlag::StopAsSelf => return Some(base.to_owned()),
                    WrapperFlag::Unknown => return None,
                }
            }
            i = j;
            while i < tokens.len() && tokens[i].is_assignment {
                i += 1;
            }
            continue;
        }
        break;
    }
    let exe = safe_executable_name(&tokens.get(i)?.value)?;
    if let Some(next) = tokens.get(i + 1)
        && !next.is_assignment
        && let Some(sub) = allowlisted_subcommand(exe, &next.value)
    {
        if matches!(exe, "npm" | "pnpm" | "yarn" | "bun")
            && sub == "run"
            && let Some(script) = tokens
                .get(i + 2)
                .filter(|t| !t.is_assignment)
                .and_then(|t| allowlisted_script_name(&t.value))
        {
            return Some(format!("{exe} run {script}"));
        }
        return Some(format!("{exe} {sub}"));
    }
    Some(exe.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_never_exposes_file_bodies_or_secrets() {
        let write = json!({
            "file_path": "/tmp/app/config.rs",
            "content": "const SECRET: &str = \"sk-1234567890abcdef\";",
        });
        assert_eq!(
            summarize_tool_input("Write", &write).as_deref(),
            Some("/tmp/app/config.rs")
        );

        let edit = json!({
            "file_path": "/tmp/app/lib.rs",
            "old_string": "secret_old_code",
            "new_string": "secret_new_code",
        });
        assert_eq!(
            summarize_tool_input("Edit", &edit).as_deref(),
            Some("/tmp/app/lib.rs")
        );

        let synthetic_commands = [
            (
                "curl -u synth_user:synth_pass_999 https://example.test/private?k=v",
                Some("curl"),
                &["synth_user", "synth_pass_999", "private"][..],
            ),
            (
                "curl -H 'Authorization: Token synth_raw_tok_123' https://example.test",
                Some("curl"),
                &["synth_raw_tok_123", "Authorization"][..],
            ),
            (
                "curl -H 'Cookie: a=1; sid=synth_cookie_xyz' https://example.test",
                Some("curl"),
                &["synth_cookie_xyz", "Cookie"][..],
            ),
            (
                "PASSWORD=\"synth part1 part2\" ./deploy.sh --env prod",
                Some("deploy.sh"),
                &["PASSWORD", "synth", "part1", "part2"][..],
            ),
            (
                "PASSWORD=\"synth part1 part2\"",
                None,
                &["PASSWORD", "synth", "part1", "part2"][..],
            ),
            (
                "mysql -psynth_db_pass appdb",
                Some("mysql"),
                &["synth_db_pass", "appdb"][..],
            ),
            (
                "API_KEY=supersecret curl -H 'Authorization: Bearer sk-1234567890abcdef' https://user:pass@api.example.com/v1?token=abc",
                Some("curl"),
                &[
                    "supersecret",
                    "sk-1234567890abcdef",
                    "user:pass",
                    "token=abc",
                ][..],
            ),
            (
                "git -c http.extraheader=AUTHORIZATION:synth_hdr status",
                Some("git"),
                &["synth_hdr", "extraheader"][..],
            ),
            (
                "env FOO=\"synth val\" cargo test --workspace",
                Some("cargo test"),
                &["synth", "FOO"][..],
            ),
            (
                "npm run build -- --token synth_build_tok",
                Some("npm run build"),
                &["synth_build_tok"][..],
            ),
            (
                "echo sk-synth1234567890",
                Some("echo"),
                &["sk-synth1234567890"][..],
            ),
            (
                "vault_cli synth_master_pw",
                Some("vault_cli"),
                &["synth_master_pw"][..],
            ),
            (
                "env -u SYNTH_SECRET_VAR curl https://example.test",
                Some("curl"),
                &["SYNTH_SECRET_VAR", "example.test"][..],
            ),
            (
                "env --unset SYNTH_SECRET_VAR -C /tmp/work nice -n 5 cargo test --workspace",
                Some("cargo test"),
                &["SYNTH_SECRET_VAR", "/tmp/work"][..],
            ),
            (
                "env -iu SYNTH_SECRET_VAR git sk-synth1234567890",
                Some("git"),
                &["SYNTH_SECRET_VAR", "sk-synth1234567890"][..],
            ),
            (
                "npm run sk-synth1234567890",
                Some("npm run"),
                &["sk-synth1234567890"][..],
            ),
            ("env -u SYNTH_SECRET_VAR", None, &["SYNTH_SECRET_VAR"][..]),
            (
                "command -v sk-synth1234567890",
                Some("command"),
                &["sk-synth1234567890"][..],
            ),
            (
                "env -S 'FOO=synth_pw curl https://example.test'",
                None,
                &["synth_pw", "FOO"][..],
            ),
            (
                "env -S 'echo -n' synth_secret_token",
                None,
                &["synth_secret_token", "echo"][..],
            ),
            (
                "env --split-string='curl -s' synth_secret_token",
                None,
                &["synth_secret_token", "curl"][..],
            ),
            (
                "env --split-string 'curl -s' synth_secret_token",
                None,
                &["synth_secret_token", "curl"][..],
            ),
            (
                "env -Secho synth_secret_token",
                None,
                &["synth_secret_token", "echo"][..],
            ),
            (
                "env -iS 'echo -n' synth_secret_token",
                None,
                &["synth_secret_token", "echo"][..],
            ),
            (
                "env -iSecho synth_secret_token",
                None,
                &["synth_secret_token", "echo"][..],
            ),
            (
                "env -0 synth_secret_token",
                None,
                &["synth_secret_token"][..],
            ),
            (
                "env --argv0 synth_fake_argv0 curl https://example.test",
                Some("curl"),
                &["synth_fake_argv0", "example.test"][..],
            ),
            (
                "env --argv0=synth_fake_argv0 curl https://example.test",
                Some("curl"),
                &["synth_fake_argv0"][..],
            ),
            (
                "env -a synth_fake_argv0 curl https://example.test",
                Some("curl"),
                &["synth_fake_argv0"][..],
            ),
            (
                "env -ia synth_fake_argv0 curl https://example.test",
                Some("curl"),
                &["synth_fake_argv0"][..],
            ),
            (
                "env -asynth_fake_argv0 curl https://example.test",
                Some("curl"),
                &["synth_fake_argv0"][..],
            ),
            (
                "env -uSYNTH_SECRET_VAR curl https://example.test",
                Some("curl"),
                &["SYNTH_SECRET_VAR"][..],
            ),
            (
                "env --argv0 synth_fake_argv0",
                None,
                &["synth_fake_argv0"][..],
            ),
            (
                "env --unknown-flag synth_secret_arg curl https://example.test",
                None,
                &["synth_secret_arg", "unknown"][..],
            ),
            (
                "env -Z synth_secret_arg curl https://example.test",
                None,
                &["synth_secret_arg"][..],
            ),
            (
                "env --block-signal synth_secret_arg curl https://example.test",
                None,
                &["synth_secret_arg"][..],
            ),
            (
                "env --block-signal=SIGINT curl https://example.test",
                Some("curl"),
                &["SIGINT"][..],
            ),
            (
                "nice --unknown-opt synth_secret_arg cargo test",
                None,
                &["synth_secret_arg"][..],
            ),
            ("time -f '%e' cargo test", Some("cargo test"), &["%e"][..]),
            (
                "time --unknown-opt synth_secret_arg cargo test",
                None,
                &["synth_secret_arg"][..],
            ),
            ("2>/dev/null cargo test", None, &["2"][..]),
        ];
        for (command, expected, forbidden) in synthetic_commands {
            let bash = json!({
                "command": command,
                "description": "Free text description with synth_pass_999",
            });
            let summary = summarize_tool_input("Bash", &bash);
            assert_eq!(summary.as_deref(), expected, "command: {command}");
            if let Some(text) = summary {
                for secret in forbidden {
                    assert!(!text.contains(secret), "leaked {secret} in {text}");
                }
                assert!(!text.contains("synth_pass_999"));
            }
        }

        let fetch = json!({
            "url": "https://user:synth_url_pass@example.test:8443/hooks/synth_hook_tok?api_key=synth_q",
        });
        assert_eq!(
            summarize_tool_input("WebFetch", &fetch).as_deref(),
            Some("https://example.test:8443")
        );
        for (url, expected) in [
            (
                "http://localhost:8080/api?k=synth",
                Some("http://localhost:8080"),
            ),
            ("http://127.0.0.1:9000/v1", Some("http://127.0.0.1:9000")),
            ("http://[::1]:8080/v1", Some("http://[::1]:8080")),
            ("https://user:synth-pass/x", None),
            ("https://user:1234/x", None),
            ("https://[user:synth-pass]/x", None),
            ("https://example.test:notaport/x", None),
            ("https://example.test:99999/x", None),
            ("https://example.test:0/x", None),
            ("https://example.test:/x", None),
            ("https://999.999/x", None),
            ("secret://synth_vault_item/v1", None),
        ] {
            let summary = summarize_tool_input("WebFetch", &json!({"url": url}));
            assert_eq!(summary.as_deref(), expected, "url: {url}");
        }

        let grep = json!({"pattern": "synth_raw_tok_123", "path": "src/"});
        assert_eq!(summarize_tool_input("Grep", &grep).as_deref(), Some("src/"));

        let search = json!({"query": "private health records"});
        assert_eq!(summarize_tool_input("WebSearch", &search), None);

        let ask = json!({
            "questions": [{"header": "sk-synth123", "question": "secret question?"}],
        });
        assert_eq!(summarize_tool_input("AskUserQuestion", &ask), None);

        let multiline_read = json!({"file_path": "/tmp/a\nSECRET=synth_pw"});
        assert_eq!(summarize_tool_input("Read", &multiline_read), None);

        let unknown = json!({
            "secret_blob": "very-private-payload",
            "description": "synth_raw_tok_123",
            "path": "/v1/secrets/synth_item?token=sk-123",
        });
        assert_eq!(summarize_tool_input("CustomTool", &unknown), None);
    }
}
