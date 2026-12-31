use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use cortana_core::{BoxError, ToolContext};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, Command},
    task::JoinSet,
    time,
};

#[cfg(windows)]
use cortana_platform::JobChild as Child;
#[cfg(unix)]
use tokio::process::Child;

use crate::{
    Activity, Approval, Codex, Driver, Permission, Question, Request, SessionInfo, WaitOutcome,
    registry::{Flight, Registry, Session},
    truncate,
};

mod dsh;

const EXIT_GRACE: Duration = Duration::from_secs(2);
const STDERR_TAIL: usize = 4096;

// JobObject::wait also waits for descendants, which can outlive the protocol.
async fn wait_leader(child: &mut Child) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(windows)]
    return child.inner_mut().wait().await;
    #[cfg(unix)]
    return child.wait().await;
}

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
        let name = registry.name;
        let title = title.as_deref().map(str::trim);
        if title == Some("") {
            return Err("title must be nonempty".into());
        }
        let (flight, session) = if let Some(id) = id {
            if cwd.is_some() {
                return Err(
                    format!("cwd is only allowed when starting a new {name} session").into(),
                );
            }
            let title = title.map(str::to_owned);
            let prompt = prompt.to_owned();
            let (flight, session) = registry
                .begin(&id, move |id, saved| {
                    let mut session =
                        saved.ok_or_else(|| format!("Unknown {name} session {id}"))?;
                    if let Some(title) = title {
                        session.info.title = title;
                    }
                    session.begin(prompt);
                    Ok(session)
                })
                .await?;
            (Some(flight), session)
        } else {
            let cwd = cwd
                .filter(|path| path.is_absolute() && path.is_dir())
                .ok_or("cwd must be an absolute path to an existing directory")?;
            let title =
                title.ok_or_else(|| format!("title is required for a new {name} session"))?;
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
                history: Vec::new(),
            };
            (None, session)
        };
        Ok(Self { flight, session })
    }

    async fn identify(
        &mut self,
        registry: &Registry,
        id: &str,
        prompt: &str,
    ) -> Result<(), BoxError> {
        let name = registry.name;
        if self.flight.is_some() {
            if self.session.info.id != id {
                return Err(format!(
                    "{name} reported session {id} while running session {}",
                    self.session.info.id
                )
                .into());
            }
            return Ok(());
        }
        self.session.info.id = id.to_owned();
        let new_session = self.session.clone();
        let prompt = prompt.to_owned();
        let (flight, session) = registry
            .begin(id, move |_, saved| {
                if saved.is_some() {
                    return Err(format!("{name} returned an existing ID for a new session").into());
                }
                let mut session = new_session;
                session.begin(prompt);
                Ok(session)
            })
            .await?;
        self.session = session;
        self.flight = Some(flight);
        Ok(())
    }
}

impl Codex {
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
        let rename = title.is_some();
        let mut turn = Turn::prepare(registry, session, cwd, title, &prompt).await?;
        let info = &turn.session.info;
        let mut command = Command::new(&self.0.command);
        command.args(&self.0.args);
        let name = self.0.driver.name();
        match self.0.driver {
            Driver::Codex => {
                command.args(["app-server", "--listen", "stdio://"]);
            }
            Driver::Dsh => {
                command
                    .args(["--profile", "acp"])
                    .env("DSH_PERMISSION_MODE", "read-only");
            }
        };
        command
            .current_dir(&info.cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        let mut command = cortana_platform::job(command);
        let mut child = command.spawn().map_err(|error| {
            format!(
                "Could not start {name} ({}): {error}",
                self.0.command.display()
            )
        })?;
        let mut stderr = JoinSet::new();
        #[cfg(unix)]
        let pipe = child.stderr.take();
        #[cfg(windows)]
        let pipe = child.stderr().take();
        stderr.spawn(stderr_tail(pipe.expect("piped stderr")));
        // Exchanging messages owns stdin. Returning closes it before waiting for exit.
        let exchange = self
            .exchange(ctx, &mut turn, &prompt, rename, &mut child)
            .await;
        let exit = match time::timeout(EXIT_GRACE, wait_leader(&mut child)).await {
            Ok(exit) => exit?,
            Err(_) => {
                #[cfg(unix)]
                child.kill().await?;
                #[cfg(windows)]
                child.start_kill()?;
                wait_leader(&mut child).await?
            }
        };
        #[cfg(windows)]
        {
            let _ = child.start_kill();
            drop(child);
        }
        let result = match exchange {
            Ok(Some(result)) => result,
            other => {
                let detail = other
                    .err()
                    .map_or_else(String::new, |error| format!(": {error}"));
                let tail = match time::timeout(EXIT_GRACE, stderr.join_next()).await {
                    Ok(Some(Ok(tail)))
                        if self.0.driver == Driver::Codex && !tail.trim().is_empty() =>
                    {
                        format!("\n{}", tail.trim())
                    }
                    _ => String::new(),
                };
                return Err(
                    format!("{name} exited without a result ({exit}){detail}{tail}").into(),
                );
            }
        };
        let flight = turn.flight.ok_or("Missing coding session ID")?;
        let mut session = turn.session;
        let ResultMessage {
            status,
            text,
            duration_ms,
            denied,
        } = result;
        if let Some(record) = session.history.last_mut() {
            record.duration_ms = Some(duration_ms);
        }
        let reply = json!({
            "session": session.info.id, "title": session.info.title, "cwd": session.info.cwd,
            "status": status, "result": truncate(&text, 20_000),
            "duration_seconds": duration_ms as f64 / 1000.0, "denied": denied,
        });
        registry.finish(&flight, session, status, text).await?;
        Ok(reply.to_string())
    }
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

/// Marks the point at which a permission request actually blocks on its owner.
/// A default handle has no observer.
#[derive(Default)]
pub struct OwnerWait(Option<Box<dyn FnOnce() + Send>>);

impl OwnerWait {
    /// Report a wait once, even for a group of questions.
    pub fn enter(&mut self) {
        if let Some(enter) = self.0.take() {
            enter();
        }
    }
}

struct OwnerWaitGuard<'a> {
    code: &'a Codex,
    ctx: &'a ToolContext,
    tool_id: Option<String>,
    entered: Arc<AtomicBool>,
    outcome: WaitOutcome,
}

impl<'a> OwnerWaitGuard<'a> {
    fn pair(
        code: &'a Codex,
        ctx: &'a ToolContext,
        tool_id: Option<String>,
        tool: &str,
        summary: Option<String>,
    ) -> (Self, OwnerWait) {
        let entered = Arc::new(AtomicBool::new(false));
        let guard = Self {
            code,
            ctx,
            tool_id: tool_id.clone(),
            entered: entered.clone(),
            outcome: WaitOutcome::Interrupted,
        };
        let Some(observer) = code.0.observer.get().cloned() else {
            return (guard, OwnerWait::default());
        };
        let ctx = ctx.clone();
        let activity = Activity::WaitingOwner {
            tool_id,
            tool: tool.to_owned(),
            summary,
        };
        let wait = OwnerWait(Some(Box::new(move || {
            entered.store(true, Ordering::Relaxed);
            observer.on_activity(&ctx, activity);
        })));
        (guard, wait)
    }
}

impl Drop for OwnerWaitGuard<'_> {
    fn drop(&mut self) {
        if self.entered.load(Ordering::Relaxed) {
            self.code.emit(
                self.ctx,
                Activity::Resumed {
                    tool_id: self.tool_id.take(),
                    outcome: self.outcome,
                },
            );
        }
    }
}

struct ResultMessage {
    status: &'static str,
    text: String,
    duration_ms: u64,
    denied: Vec<Value>,
}

const HOME_DENY: &[&str] = &[
    "~/.cortana",
    "~/.codex/auth.json",
    "~/.claude/.credentials.json",
    "~/.ssh",
    "~/.gnupg",
    "~/.aws",
    "~/.azure",
    "~/.kube",
    "~/.password-store",
    "~/.1password",
    "~/.op",
    "~/.bitwarden",
    "~/.sops",
    "~/.config/gh",
    "~/.config/gcloud",
    "~/.config/stripe",
    "~/.netrc",
    "~/.npmrc",
    "~/.pypirc",
    "~/.git-credentials",
    "~/.pgpass",
    "~/.my.cnf",
    "~/.docker/config.json",
    "~/.cargo/credentials",
    "~/.cargo/credentials.toml",
    "~/.vault-token",
    "~/Library/Keychains",
    "~/Library/Cookies",
];

const WORKSPACE_DENY: &[&str] = &[
    ".env",
    ".env.local",
    ".env.*.local",
    ".env.development",
    ".env.production",
    ".env.staging",
    ".env.test",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "*.kdbx",
];

fn sandbox_path(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    let text = text
        .strip_prefix(r"\\?\")
        .filter(|rest| rest.as_bytes().get(1) == Some(&b':'))
        .unwrap_or(text);
    Some(text.to_owned())
}

fn deny_reads(cwd: &Path, sessions_path: &Path) -> Map<String, Value> {
    let mut fs = Map::new();
    for path in HOME_DENY {
        fs.insert((*path).into(), "none".into());
    }
    if let Some(parent) = sessions_path
        .parent()
        .filter(|parent| parent.parent().is_some() && !cwd.starts_with(parent))
    {
        if let Some(dir) = sandbox_path(parent) {
            fs.insert(dir, "none".into());
        }
    } else if let Some(file) = sandbox_path(sessions_path) {
        fs.insert(file, "none".into());
    }
    if let Some(root) = sandbox_path(cwd) {
        let prefix = root.trim_end_matches(['/', '\\']);
        for pattern in WORKSPACE_DENY {
            fs.insert(format!("{prefix}/{pattern}"), "none".into());
            fs.insert(format!("{prefix}/**/{pattern}"), "none".into());
        }
    }
    fs
}

fn lockdown(
    result: &Value,
    cwd: &Path,
    sessions_path: &Path,
) -> Result<Map<String, Value>, BoxError> {
    let config = result["config"]
        .as_object()
        .ok_or("Missing Codex configuration")?;
    let mut overrides = Map::new();
    overrides.insert("default_permissions".into(), "cortana".into());
    overrides.insert(
        "permissions".into(),
        json!({
            "cortana": {
                "extends": ":read-only",
                "network": {"enabled": false},
                "filesystem": deny_reads(cwd, sessions_path),
            }
        }),
    );
    overrides.insert(
        "features.default_mode_request_user_input".into(),
        true.into(),
    );
    for feature in [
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
        overrides.insert(format!("features.{feature}"), false.into());
    }
    overrides.insert("web_search".into(), "disabled".into());
    if let Some(servers) = config.get("mcp_servers") {
        for name in servers
            .as_object()
            .ok_or("Invalid Codex MCP configuration")?
            .keys()
        {
            overrides.insert(format!("mcp_servers.{name}.enabled"), false.into());
        }
    }
    Ok(overrides)
}

struct Rpc<'a> {
    code: &'a Codex,
    ctx: &'a ToolContext,
    child: &'a mut Child,
    stdin: ChildStdin,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    next_id: u64,
}

impl Codex {
    async fn exchange(
        &self,
        ctx: &ToolContext,
        turn: &mut Turn,
        prompt: &str,
        rename: bool,
        child: &mut Child,
    ) -> Result<Option<ResultMessage>, BoxError> {
        #[cfg(unix)]
        let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
        #[cfg(windows)]
        let (stdin, stdout) = (child.stdin().take(), child.stdout().take());
        let mut rpc = Rpc {
            code: self,
            ctx,
            child,
            stdin: stdin.expect("piped stdin"),
            lines: BufReader::new(stdout.expect("piped stdout")).lines(),
            next_id: 0,
        };
        if self.0.driver == Driver::Dsh {
            return rpc.dsh_turn(turn, prompt).await;
        }
        let info = &turn.session.info;
        let resume = turn.flight.is_some();
        if resume {
            self.emit(
                ctx,
                Activity::Session {
                    session_id: info.id.clone(),
                },
            );
        }
        rpc.call("initialize", json!({
            "clientInfo":{"name":"cortana","title":"Cortana","version":env!("CARGO_PKG_VERSION")},
            "capabilities":{"experimentalApi":true}
        })).await?;
        write_line(&mut rpc.stdin, json!({"method":"initialized"})).await?;
        let config = lockdown(
            &rpc.call(
                "config/read",
                json!({
                    "includeLayers":false,"cwd":info.cwd
                }),
            )
            .await?,
            &info.cwd,
            &self.0.sessions.path,
        )?;
        let mut params = json!({
            "cwd":info.cwd, "approvalPolicy":"untrusted", "approvalsReviewer":"user",
            "config":config, "persistExtendedHistory":true
        });
        let method = if resume {
            params["threadId"] = json!(info.id);
            "thread/resume"
        } else {
            "thread/start"
        };
        let result = rpc.call(method, params).await?;
        let id = nonempty(&result["thread"]["id"])
            .ok_or("Missing Codex thread ID")?
            .to_owned();
        // A resume response may contain the full thread history.
        drop(result);
        turn.identify(&self.0.sessions, &id, prompt).await?;
        if !resume {
            self.emit(
                ctx,
                Activity::Session {
                    session_id: id.clone(),
                },
            );
        }
        let info = &turn.session.info;
        if !resume || rename {
            rpc.call("thread/name/set", json!({"threadId":id, "name":info.title}))
                .await?;
        }
        let started = Instant::now();
        let request = rpc
            .send(
                "turn/start",
                json!({
                    "threadId":id, "input":[{"type":"text","text":prompt,"text_elements":[]}],
                    "cwd":info.cwd, "approvalPolicy":"untrusted", "approvalsReviewer":"user",
                    "sandboxPolicy":{"type":"readOnly","networkAccess":false}
                }),
            )
            .await?;
        rpc.run(&mut turn.session, request, started).await
    }
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}

fn response(method: &str, mut message: Value) -> Result<Value, BoxError> {
    if !message["error"].is_null() {
        // Older CLIs do not support naming a thread. No other request is optional.
        if method == "thread/name/set" {
            return Ok(Value::Null);
        }
        let reason = message["error"]["message"].as_str().unwrap_or("RPC error");
        return Err(format!("Codex {method} failed: {reason}").into());
    }
    message
        .get_mut("result")
        .map(Value::take)
        .ok_or_else(|| format!("Missing Codex {method} result").into())
}

impl Rpc<'_> {
    async fn send(&mut self, method: &str, params: Value) -> Result<u64, BoxError> {
        self.next_id += 1;
        write_line(
            &mut self.stdin,
            json!({"id":self.next_id, "method":method, "params":params}),
        )
        .await?;
        Ok(self.next_id)
    }

    async fn read(&mut self) -> Result<Value, BoxError> {
        let line = self.lines.next_line().await?.ok_or("Codex closed stdout")?;
        Ok(serde_json::from_str(&line)?)
    }

    // During setup no tool is authorized, even if the peer reuses our request ID.
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, BoxError> {
        let id = self.send(method, params).await?;
        loop {
            let message = self.read().await?;
            if message.get("method").is_some() {
                if let Some(id) = message.get("id") {
                    self.reply(id, disabled(message["method"].as_str().unwrap_or_default()))
                        .await?;
                }
            } else if message["id"] == id {
                return response(method, message);
            }
        }
    }

    async fn reply(&mut self, id: &Value, result: Option<Value>) -> std::io::Result<()> {
        let reply = match result {
            Some(result) => json!({"id":id,"result":result}),
            None => json!({"id":id,"error":{"code":-32601,"message":"Unsupported server request"}}),
        };
        write_line(&mut self.stdin, reply).await
    }

    async fn run(
        &mut self,
        session: &mut Session,
        request: u64,
        started: Instant,
    ) -> Result<Option<ResultMessage>, BoxError> {
        let mut state = Events::default();
        let mut turn_id = None;
        let mut acknowledged = false;
        let mut early_completions = Vec::new();
        loop {
            let message = self.read().await?;
            let Some(method) = message["method"].as_str() else {
                if !acknowledged && message["id"] == request {
                    let result = response("turn/start", message)?;
                    turn_id = nonempty(&result["turn"]["id"]).map(str::to_owned);
                    acknowledged = true;
                    if let Some(turn) = early_completions
                        .drain(..)
                        .find(|turn: &Value| turn_id.as_deref().is_none_or(|id| turn["id"] == id))
                    {
                        return Ok(Some(state.finish(&turn, started)));
                    }
                }
                continue;
            };
            let params = &message["params"];
            let relevant = nonempty(&params["threadId"]).is_none_or(|id| id == session.info.id)
                && turn_id
                    .as_deref()
                    .is_none_or(|id| nonempty(&params["turnId"]).is_none_or(|other| other == id));
            if let Some(id) = message.get("id") {
                let result = if relevant {
                    tokio::select! {
                        _ = wait_leader(self.child) => return Ok(None),
                        answer = state.respond(self.code, self.ctx, &session.info, method, params) => answer,
                    }
                } else {
                    disabled(method)
                };
                self.reply(id, result).await?;
            } else if relevant && method == "turn/completed" {
                let turn = &params["turn"];
                if !acknowledged {
                    early_completions.push(turn.clone());
                } else if turn_id.as_deref().is_none_or(|id| turn["id"] == id) {
                    return Ok(Some(state.finish(turn, started)));
                }
            } else if relevant {
                state.observe(session, method, params, |activity| {
                    self.code.emit(self.ctx, activity)
                });
            }
        }
    }
}

fn disabled(method: &str) -> Option<Value> {
    match method {
        "execCommandApproval" | "applyPatchApproval" => Some(json!({
            "decision":{"denied":{"rejection":"Legacy approval requests are disabled."}}
        })),
        "mcpServer/elicitation/request" => Some(json!({"action":"decline"})),
        _ => None,
    }
}

#[derive(Default)]
struct Events {
    patches: HashMap<String, Value>,
    deltas: HashMap<String, String>,
    last_delta: String,
    message: String,
    final_answer: bool,
    denied: Vec<Value>,
}

impl Events {
    fn observe(
        &mut self,
        session: &mut Session,
        method: &str,
        params: &Value,
        emit: impl Fn(Activity),
    ) {
        let item = &params["item"];
        let item_id = nonempty(&params["itemId"])
            .or_else(|| nonempty(&item["id"]))
            .unwrap_or_default();
        match method {
            "thread/tokenUsage/updated" => {
                let usage = &params["tokenUsage"];
                let tokens = usage["last"]["inputTokens"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .or_else(|| usage["total"]["inputTokens"].as_u64())
                    .unwrap_or_default();
                if tokens > 0 {
                    session.context_tokens = tokens;
                    emit(Activity::ContextTokens { tokens });
                }
            }
            "item/fileChange/patchUpdated" => {
                if let Some(changes) = [&params["changes"], &item["changes"]]
                    .into_iter()
                    .find(|v| v.is_array())
                {
                    self.patches.insert(item_id.into(), changes.clone());
                }
            }
            "item/agentMessage/delta" => {
                if let Some(delta) = params["delta"].as_str().filter(|s| !s.is_empty()) {
                    self.last_delta = item_id.into();
                    self.deltas
                        .entry(item_id.into())
                        .or_default()
                        .push_str(delta);
                }
            }
            "item/started" | "item/completed" => {
                let done = method == "item/completed";
                let failed = matches!(item["status"].as_str(), Some("failed" | "declined"));
                let (name, summary, is_error) = match item["type"].as_str() {
                    Some("commandExecution") => {
                        let summary = if done {
                            String::new()
                        } else {
                            command_summary(item["command"].as_str().unwrap_or_default())
                        };
                        (
                            "Bash",
                            summary,
                            failed || item["exitCode"].as_i64().is_some_and(|c| c != 0),
                        )
                    }
                    Some("fileChange") => {
                        let summary = if done {
                            self.patches.remove(item_id);
                            String::new()
                        } else {
                            let changes = &item["changes"];
                            self.patches.insert(item_id.into(), changes.clone());
                            format!("{} files", changes.as_array().map_or(0, Vec::len))
                        };
                        ("ApplyPatch", summary, failed)
                    }
                    Some("agentMessage") if done => {
                        self.capture(item);
                        return;
                    }
                    _ => return,
                };
                emit(Activity::Tool {
                    id: item_id.into(),
                    name: name.into(),
                    summary,
                    done,
                    is_error: done && is_error,
                });
            }
            _ => {}
        }
    }

    fn capture(&mut self, item: &Value) {
        let is_final = item["phase"] == "final_answer";
        if item["type"] == "agentMessage"
            && (is_final || !self.final_answer)
            && let Some(text) = nonempty(&item["text"])
        {
            self.message = text.into();
            self.final_answer = is_final;
        }
    }

    fn finish(mut self, turn: &Value, started: Instant) -> ResultMessage {
        if let Some(items) = turn["items"].as_array() {
            for item in items {
                self.capture(item);
            }
        }
        let mut text = if self.message.is_empty() {
            self.deltas.remove(&self.last_delta).unwrap_or_default()
        } else {
            self.message
        };
        let status = if turn["status"] == "completed" {
            "success"
        } else {
            "error"
        };
        if status == "error"
            && let Some(error) = nonempty(&turn["error"]["message"])
            && !text.contains(error)
        {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(error);
        }
        ResultMessage {
            text,
            status,
            denied: self.denied,
            duration_ms: turn["durationMs"]
                .as_u64()
                .unwrap_or_else(|| started.elapsed().as_millis() as u64),
        }
    }

    async fn respond(
        &mut self,
        code: &Codex,
        ctx: &ToolContext,
        session: &SessionInfo,
        method: &str,
        params: &Value,
    ) -> Option<Value> {
        let item = nonempty(&params["itemId"]);
        let id = item.map(str::to_owned);
        if method == "item/tool/requestUserInput" {
            let (mut guard, mut wait) =
                OwnerWaitGuard::pair(code, ctx, id, "AskUserQuestion", None);
            let mut answers = Map::new();
            let mut outcome = WaitOutcome::Allowed;
            for raw in params["questions"].as_array().into_iter().flatten() {
                let Ok(q) = serde_json::from_value::<Question>(raw.clone()) else {
                    break;
                };
                let Some(answer) = code.0.approver.answer(ctx, session, &q, &mut wait).await else {
                    outcome = WaitOutcome::Denied;
                    break;
                };
                let values = if q.multi_select {
                    answer.split(", ").collect::<Vec<_>>()
                } else {
                    vec![answer.as_str()]
                };
                answers.insert(q.id, json!({"answers":values}));
            }
            guard.outcome = outcome;
            return Some(json!({"answers":answers}));
        }
        let permissions = method == "item/permissions/requestApproval";
        let mut reason = nonempty(&params["reason"]).map(str::to_owned);
        let (tool, input, blocked_path) = match method {
            "item/commandExecution/requestApproval" => {
                if let Some(command) = nonempty(&params["command"])
                    && params["kind"] != "writeStdin"
                {
                    let mut command = unwrap_shell_command(command);
                    let cwd = params["cwd"]
                        .as_str()
                        .filter(|cwd| Path::new(cwd) != session.cwd);
                    if let Some(cwd) = cwd {
                        command = format!("cd -- {} && {command}", posix_quote(cwd));
                    }
                    let mut input = json!({"command":command});
                    let network = &params["networkApprovalContext"];
                    if !network.is_null() {
                        input["network"] = network.clone();
                        if reason.is_none() {
                            reason = Some(format!(
                                "Network access to {}",
                                nonempty(&network["host"]).unwrap_or("unknown host")
                            ));
                        }
                    }
                    ("Bash", input, cwd.map(PathBuf::from))
                } else {
                    ("WriteStdin", params.clone(), None)
                }
            }
            "item/fileChange/requestApproval" => {
                // Never let an incomplete inline preview hide an already advertised target.
                let cached = item
                    .and_then(|id| self.patches.get(id))
                    .and_then(Value::as_array);
                let inline = params["changes"].as_array();
                let changes = inline.or(cached).map(Vec::as_slice).unwrap_or_default();
                let paths = unique_paths(
                    cached
                        .into_iter()
                        .chain(inline)
                        .flatten()
                        .flat_map(|change| [&change["path"], &change["kind"]["move_path"]]),
                );
                let mut input = json!({"paths":paths,"changes":changes});
                if let Some(first) = paths.first() {
                    input["file_path"] = json!(first);
                }
                (
                    "ApplyPatch",
                    input,
                    nonempty(&params["grantRoot"]).map(PathBuf::from),
                )
            }
            "item/permissions/requestApproval" => {
                let fs = &params["permissions"]["fileSystem"];
                let paths =
                    unique_paths(
                        ["read", "write"]
                            .into_iter()
                            .flat_map(|key| fs[key].as_array().into_iter().flatten())
                            .chain(fs["entries"].as_array().into_iter().flatten().flat_map(
                                |entry| [&entry["path"]["path"], &entry["path"]["pattern"]],
                            )),
                    );
                (
                    "RequestPermissions",
                    json!({"paths":paths,"permissions":params["permissions"],"cwd":params["cwd"]}),
                    params["cwd"].as_str().map(PathBuf::from),
                )
            }
            _ => return disabled(method),
        };
        let permission = Permission {
            tool: tool.into(),
            input,
            reason,
            blocked_path,
            suggestions: Vec::new(),
        };
        let wait_summary = match tool {
            "Bash" => {
                let s = command_summary(permission.input["command"].as_str().unwrap_or_default());
                (!s.is_empty()).then_some(s)
            }
            "ApplyPatch" => permission.input["paths"]
                .as_array()
                .map(|paths| format!("{} files", paths.len())),
            _ => None,
        };
        let (mut guard, mut wait) = OwnerWaitGuard::pair(code, ctx, id, tool, wait_summary);
        let allowed = match code
            .0
            .approver
            .approve(ctx, session, &permission, &mut wait)
            .await
        {
            Approval::Allow | Approval::AllowAlways => true,
            Approval::Deny { message } => {
                self.denied.push(json!({"tool":tool,"input":truncate(&permission.input.to_string(),300),"reason":truncate(&message,300)}));
                false
            }
        };
        guard.outcome = if allowed {
            WaitOutcome::Allowed
        } else {
            WaitOutcome::Denied
        };
        Some(match (permissions, allowed) {
            (true, true) => {
                json!({"permissions":params["permissions"],"scope":"turn","strictAutoReview":true})
            }
            (true, false) => json!({"permissions":{},"scope":"turn"}),
            (false, true) => json!({"decision":"accept"}),
            (false, false) => json!({"decision":"decline"}),
        })
    }
}

fn unique_paths<'a>(values: impl Iterator<Item = &'a Value>) -> Vec<&'a str> {
    let mut seen = std::collections::HashSet::new();
    values
        .filter_map(nonempty)
        .filter(|path| seen.insert(*path))
        .collect()
}

fn posix_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

// Decode exactly one outer argument list. Never evaluate expansions or operators.
fn shell_words(raw: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut chars = raw.chars().peekable();
    while let Some(&first) = chars.peek() {
        if first == ' ' || first == '\t' {
            chars.next();
            continue;
        }
        let mut word = String::new();
        while let Some(ch) = chars.next() {
            match ch {
                ' ' | '\t' => break,
                '\'' => loop {
                    let next = chars.next()?;
                    if next == '\'' {
                        break;
                    }
                    word.push(next);
                },
                '"' => loop {
                    let next = chars.next()?;
                    match next {
                        '"' => break,
                        '$' | '`' => return None,
                        '\\' if matches!(chars.peek(), Some('\\' | '"' | '$' | '`')) => {
                            word.push(chars.next()?);
                        }
                        _ => word.push(next),
                    }
                },
                '\\' => word.push(chars.next()?),
                ';' | '&' | '|' | '<' | '>' | '(' | ')' | '$' | '`' | '*' | '?' | '[' | ']'
                | '{' | '}' | '~' | '#' | '\n' | '\r' => return None,
                _ => word.push(ch),
            }
        }
        words.push(word);
    }
    Some(words)
}

fn unwrap_shell_command(raw: &str) -> String {
    let Some(words) = shell_words(raw) else {
        return raw.into();
    };
    let [program, flags @ .., script] = words.as_slice() else {
        return raw.into();
    };
    let shell = matches!(
        program.as_str(),
        "zsh"
            | "/bin/zsh"
            | "/usr/bin/zsh"
            | "bash"
            | "/bin/bash"
            | "/usr/bin/bash"
            | "sh"
            | "/bin/sh"
            | "/usr/bin/sh"
    ) && matches!(flags, [flag] if matches!(flag.as_str(), "-c" | "-lc"));
    let powershell = matches!(
        program.to_ascii_lowercase().as_str(),
        "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe"
    ) && flags.split_last().is_some_and(|(command, options)| {
        (command.eq_ignore_ascii_case("-command") || command.eq_ignore_ascii_case("-c"))
            && options.iter().all(|opt| {
                opt.eq_ignore_ascii_case("-noprofile")
                    || opt.eq_ignore_ascii_case("-noninteractive")
            })
    });
    if shell || powershell {
        script.clone()
    } else {
        raw.into()
    }
}

fn command_summary(raw: &str) -> String {
    let command = unwrap_shell_command(raw);
    match command.split_whitespace().next() {
        Some(
            name @ ("cargo" | "git" | "ls" | "pwd" | "cat" | "rg" | "grep" | "find" | "npm"
            | "pnpm" | "yarn" | "python" | "python3" | "make" | "go" | "node" | "rustc"
            | "mkdir" | "cd"),
        ) => name.into(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unwraps_only_a_single_script_argument() {
        for (wrapped, script) in [
            (
                r#"/bin/zsh -lc 'git diff -- "a b"'"#,
                r#"git diff -- "a b""#,
            ),
            (r#"bash -c 'echo '\''quoted'\'''"#, "echo 'quoted'"),
            (r#"/bin/sh -c "echo \\ \" \$ \` \q""#, "echo \\ \" $ ` \\q"),
            ("sh -c ls\\ -al", "ls -al"),
            (
                "pwsh -NoProfile -NonInteractive -Command 'Get-Location'",
                "Get-Location",
            ),
            ("PowerShell.exe -c \"Get-Content foo\"", "Get-Content foo"),
        ] {
            assert_eq!(unwrap_shell_command(wrapped), script);
        }
        for raw in [
            "sh -c 'unterminated",
            "bash -c \"missing",
            "zsh -lc 'pwd' arg",
            "ls -al",
            "sh -c pwd;ls",
            "pwsh -File foo",
            "sh -c echo\\",
            "/tmp/evil/zsh -lc 'ls'",
            "./sh -c 'ls'",
            "/bin/zsh -lc \"ls $(touch /tmp/pwn)\"",
            "/bin/zsh -lc \"echo `id`\"",
            "/bin/zsh -lc $SCRIPT",
            "~/zsh -lc 'ls'",
        ] {
            assert_eq!(unwrap_shell_command(raw), raw);
        }
    }
}
