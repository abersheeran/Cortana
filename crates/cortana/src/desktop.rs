//! The desktop conversation and its newline-delimited JSON protocol.

mod history;
mod prompts;
mod stdio;

use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions, TryLockError},
    num::NonZeroU64,
    path::Path,
    pin::{Pin, pin},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use cortana_channel_telegram::Reply;
use cortana_claude_code::ClaudeCode;
use cortana_core::{BoxError, RunEvent, Tape};
use cortana_live::Outbox;
use cortana_mcp::Mcp;
use cortana_store_sqlite::SqliteTapeStore;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{
    io::{self, AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time,
};

use crate::{
    app::{App, Conversation},
    channels::{Channels, RouterOutbox},
    config::{Config, ShellApproval},
    config_write::{ChannelError, Update},
    mcp_prompts::clip,
};

pub(super) use prompts::DesktopPrompt;
pub(super) use stdio::{Stdin, Stdout};

pub(super) const DESKTOP_TAPE: &str = "desktop";

type Frames = mpsc::UnboundedReceiver<Option<Value>>;
type Queue = Arc<Mutex<VecDeque<SendParams>>>;

#[derive(Clone)]
pub(super) struct Desktop {
    frames: mpsc::UnboundedSender<Option<Value>>,
    prompts: Arc<Mutex<prompts::Prompts>>,
}

impl Desktop {
    pub(super) fn channel() -> (Self, Frames) {
        let (frames, receiver) = mpsc::unbounded_channel();
        (
            Self {
                frames,
                prompts: Arc::default(),
            },
            receiver,
        )
    }

    fn emit(&self, frame: Value) -> Result<(), BoxError> {
        self.frames
            .send(Some(frame))
            .map_err(|_| "Desktop output closed".into())
    }

    pub(super) fn notice(&self, text: &str) -> Result<(), BoxError> {
        self.emit(json!({"event": "message", "kind": "notice", "text": text, "at": now()}))
    }

    /// Emit a channel state change without touching the conversation queue.
    pub(super) fn channel_event(&self, mut channel: Value) {
        channel["event"] = json!("channel");
        let _ = self.emit(channel);
    }

    fn respond(&self, id: u64, result: Result<Value, BoxError>) {
        let _ = self.emit(match result {
            Ok(result) => json!({"id": id, "result": result}),
            Err(error) => {
                let mut response = json!({"id": id, "error": error.to_string()});
                if let Some(error) = error.downcast_ref::<ChannelError>() {
                    response["code"] = json!(error.code);
                }
                response
            }
        });
    }
}

#[async_trait]
impl Outbox for Desktop {
    fn accepts(&self, tape: &str) -> bool {
        tape == DESKTOP_TAPE
    }

    async fn send(&self, tape: &str, text: &str) -> Result<(), BoxError> {
        if !self.accepts(tape) {
            return Err("Desktop cannot deliver to that conversation".into());
        }
        self.emit(json!({"event": "message", "kind": "task", "text": text, "at": now()}))
    }
}

pub(super) fn lock(data_dir: &Path) -> Result<File, BoxError> {
    let dir = if data_dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        data_dir
    };
    let path = dir.join("desktop.lock");
    let file = (|| {
        fs::create_dir_all(dir)?;
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
    })()
    .map_err(|error| format!("Could not open {} ({error})", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(format!(
            "Cortana desktop is already running for data directory {}.",
            dir.display()
        )
        .into()),
        Err(TryLockError::Error(error)) => {
            Err(format!("Could not lock {} ({error})", path.display()).into())
        }
    }
}

pub(super) fn status(config_path: &Path, config: &Config) -> Result<Value, BoxError> {
    let config_path = std::path::absolute(config_path)?;
    let data_dir = std::path::absolute(if config.data_dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        &config.data_dir
    })?;
    Ok(json!({
        "protocol": 2,
        "version": env!("CARGO_PKG_VERSION"),
        "config_path": config_path.display().to_string(),
        "data_dir": data_dir.display().to_string(),
        "timezone": config.live.offset.to_string(),
        "model": config.openai.model,
        "tape": DESKTOP_TAPE,
        "features": {
            "claude_code": config.claude_code.is_some(),
            "shell": config.shell.as_ref().map(|shell| match shell.approval {
                ShellApproval::Auto(_) => "auto",
                ShellApproval::Ask => "ask",
                ShellApproval::Allow => "allow",
            }),
            "mcp": config.mcp.is_some(),
            "sleep_idle_minutes": config.live.idle.as_secs() / 60,
        }
    }))
}

pub(super) struct Server {
    pub desktop: Desktop,
    pub app: Arc<App>,
    pub store: Arc<SqliteTapeStore>,
    pub status: Value,
    pub claude_code: Option<ClaudeCode>,
    pub mcp: Option<Mcp>,
    pub mcp_configured: usize,
    /// Routes for task scheduling, delivery and cancellation.
    pub outbox: Arc<RouterOutbox>,
    /// Supervisor for the channels this desktop can host.
    pub channels: Channels,
}

impl Server {
    pub(super) async fn serve(
        self: Arc<Self>,
        mut input: impl AsyncBufRead + Unpin,
        mut output: impl AsyncWrite + Unpin,
        mut frames: Frames,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), BoxError> {
        let mut ready = self.status();
        ready["event"] = json!("ready");
        self.desktop.emit(ready)?;
        let (stop_scheduler, stopped) = oneshot::channel();
        let scheduler = tokio::spawn(self.app.live.clone().run_until(
            self.app.agent.clone(),
            self.outbox.clone(),
            async {
                let _ = stopped.await;
            },
        ));
        self.channels.start().await;
        let mut writer = pin!(async {
            while let Some(Some(frame)) = frames.recv().await {
                if let Err(error) = write_line(&mut output, &frame).await {
                    if matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ) {
                        break;
                    }
                    return Err(error);
                }
            }
            Ok::<_, io::Error>(())
        });
        let mut requests = JoinSet::new();
        let mut turn = None;
        let mut output_finished = false;
        let result = tokio::select! {
            biased;
            () = shutdown => Ok(()),
            result = &mut writer => {
                output_finished = true;
                result.map_err(BoxError::from)
            }
            result = self.drive(&mut input, &mut requests, &mut turn) => result,
        };
        let deadline = time::Instant::now() + Duration::from_secs(12);
        let drain = Duration::from_millis(250);
        let mut close = pin!(async {
            drop(turn);
            requests.shutdown().await;
            self.channels.shutdown().await;
            let _ = stop_scheduler.send(());
            let stopped = scheduler.await;
            if let Some(mcp) = &self.mcp {
                let _ = time::timeout_at(deadline - drain, mcp.shutdown()).await;
            }
            stopped
        });
        let stopped = if output_finished {
            close.await
        } else {
            tokio::select! {
                stopped = &mut close => {
                    // Flush completions even after EOF, without waiting on a stalled UI.
                    let _ = self.desktop.frames.send(None);
                    if let Ok(written) = time::timeout_at(deadline.min(time::Instant::now() + drain), &mut writer).await {
                        written?;
                    }
                    stopped
                }
                written = &mut writer => {
                    let stopped = close.await;
                    written?;
                    stopped
                }
            }
        };
        stopped?;
        result
    }

    fn status(&self) -> Value {
        let mut status = self.status.clone();
        status["channels"] = self.channels.summary();
        status
    }

    async fn drive(
        self: &Arc<Self>,
        input: &mut (impl AsyncBufRead + Unpin),
        requests: &mut JoinSet<()>,
        running: &mut Option<Turn>,
    ) -> Result<(), BoxError> {
        let queue = Queue::default();
        let mut line = Vec::new();
        let mut tick = time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut previous = Value::Null;
        loop {
            if running.is_none()
                && let Some(message) = queue.lock().unwrap().pop_front()
            {
                *running = Some(self.start_turn(message, queue.clone()));
            }
            let activity = self.activity(&queue, running.as_ref());
            if activity != previous {
                let mut event = activity.clone();
                event["event"] = json!("activity");
                let _ = self.desktop.emit(event);
                previous = activity;
            }
            tokio::select! {
                result = async {
                    match running.as_mut() {
                        Some(turn) => turn.work.as_mut().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let turn = running.take().expect("a turn finished");
                    self.finish_turn(&turn.id, Some(result));
                }
                bytes = input.read_until(b'\n', &mut line) => {
                    if bytes? == 0 {
                        return Ok(());
                    }
                    if let Some(request) = Request::read(&line, &self.desktop) {
                        self.request(request, &queue, running, requests);
                    }
                    line.clear();
                }
                _ = tick.tick() => (),
                Some(result) = requests.join_next() => {
                    if let Err(error) = result {
                        tracing::error!(%error, "Desktop request failed");
                    }
                }
            }
        }
    }

    fn activity(&self, queue: &Queue, turn: Option<&Turn>) -> Value {
        let (sleeping, tasks_running) = self.app.live.activity();
        json!({
            "busy": turn.is_some(),
            "queued": queue.lock().unwrap().len(),
            "sleeping": sleeping,
            "tasks_running": tasks_running,
        })
    }

    fn request(
        self: &Arc<Self>,
        request: Request,
        queue: &Queue,
        running: &mut Option<Turn>,
        requests: &mut JoinSet<()>,
    ) {
        let Request { id, method, params } = request;
        let result = match method.as_str() {
            "send" => decode::<SendParams>(params).and_then(|message| {
                if message.text.trim().is_empty() {
                    return Err("Invalid params: text must not be blank".into());
                }
                if message.message_id.trim().is_empty() {
                    return Err("Invalid params: message_id must not be blank".into());
                }
                queue.lock().unwrap().push_back(message);
                Ok(json!({}))
            }),
            "stop" => no_params(params).map(|()| {
                let stopped = if let Some(turn) = running.take() {
                    drop(turn.work);
                    self.finish_turn(&turn.id, None);
                    true
                } else {
                    false
                };
                json!({"stopped": stopped})
            }),
            "answer" => decode::<AnswerParams>(params).and_then(|answer| {
                let (id, reply) = match answer {
                    AnswerParams::Button { prompt_id, button } => {
                        (prompt_id, Reply::Button(button))
                    }
                    AnswerParams::Text { prompt_id, text } => (prompt_id, Reply::Text(text)),
                };
                self.desktop.answer(&id, reply)?;
                Ok(json!({}))
            }),
            "prompts" => no_params(params).map(|()| self.desktop.open_prompts()),
            "state" => no_params(params).map(|()| {
                let mut state = self.activity(queue, running.as_ref());
                state["turn"] = json!(running.as_ref().map(|turn| &turn.id));
                state
            }),
            "status" => no_params(params).map(|()| self.status()),
            _ => {
                let server = self.clone();
                let turn_finished = match (method.as_str(), running.as_ref()) {
                    ("sleep", Some(turn)) => Some(turn.finished.subscribe()),
                    _ => None,
                };
                let response = PendingResponse {
                    id: Some(id),
                    desktop: self.desktop.clone(),
                };
                requests.spawn(async move {
                    response.complete(server.data_request(&method, params, turn_finished).await);
                });
                return;
            }
        };
        self.desktop.respond(id, result);
    }

    async fn data_request(
        &self,
        method: &str,
        params: Value,
        turn_finished: Option<watch::Receiver<()>>,
    ) -> Result<Value, BoxError> {
        match method {
            "history" => {
                let request = decode::<HistoryParams>(params)?;
                let limit = page_limit(request.limit)?;
                let entries = self.app.agent.tape(DESKTOP_TAPE).entries().await?;
                Ok(history::history(
                    &entries,
                    request.before.map(NonZeroU64::get),
                    limit,
                ))
            }
            "sleep" => {
                no_params(params)?;
                // A slash command can hold a desktop turn without a Live turn guard.
                if let Some(mut finished) = turn_finished {
                    let _ = finished.changed().await;
                }
                Ok(json!({"summary": self.app.live.sleep().await?}))
            }
            "channels" => {
                no_params(params).map_err(|_| ChannelError::invalid("channels 不接受参数。"))?;
                Ok(self.channels.list().await?)
            }
            "channel_update" => {
                let request = decode::<Update>(params)
                    .map_err(|_| ChannelError::invalid("channel_update 的参数无效。"))?;
                Ok(self.channels.update(request).await?)
            }
            "channel_restart" => {
                let request = decode::<ChannelParams>(params)
                    .map_err(|_| ChannelError::invalid("channel_restart 的参数无效。"))?;
                Ok(self.channels.restart(&request.name).await?)
            }
            "tasks" => {
                no_params(params)?;
                Ok(json!({"tasks": self.app.live.tasks(&*self.outbox, &self.app.agent).await?}))
            }
            "task_cancel" => {
                let request = decode::<CancelParams>(params)?;
                let cancelled = self
                    .app
                    .live
                    .cancel_task(request.id.get(), self.outbox.clone())
                    .await?;
                Ok(json!({"cancelled": cancelled}))
            }
            "claude_sessions" => {
                no_params(params)?;
                let sessions = match &self.claude_code {
                    Some(code) => code.sessions().await?,
                    None => Vec::new(),
                };
                Ok(json!({"enabled": self.claude_code.is_some(), "sessions": sessions}))
            }
            "mcp_status" => {
                no_params(params)?;
                Ok(self.mcp_status().await)
            }
            "mcp_revoke" => {
                let request = decode::<RevokeParams>(params)?;
                let key = match request {
                    RevokeParams::Key { key } if !key.trim().is_empty() => Some(key),
                    RevokeParams::All { all: true } => None,
                    _ => return Err("Invalid params: supply a key or all: true".into()),
                };
                let mcp = self.mcp.as_ref().ok_or("MCP is not configured")?;
                Ok(json!({"removed": mcp.revoke_keys(key.as_deref()).await?}))
            }
            "mcp_prompts" => {
                let request = decode::<McpPromptsParams>(params)?;
                let prompts = match &self.mcp {
                    Some(mcp) => mcp.prompts(request.server.as_deref()).await?,
                    None => Vec::new(),
                };
                Ok(json!({"prompts": prompts}))
            }
            "tapes" => {
                no_params(params)?;
                Ok(json!({"tapes": self.store.tapes().await?}))
            }
            "transcript_search" => {
                let request = decode::<SearchParams>(params)?;
                let hits = self
                    .store
                    .search_transcripts(
                        &request.query,
                        request.tape.as_deref(),
                        page_limit(request.limit)?,
                    )
                    .await?;
                Ok(json!({"hits": hits}))
            }
            "transcript_read" => {
                let request = decode::<ReadParams>(params)?;
                let page = self
                    .store
                    .transcript_page(
                        &request.tape,
                        request.from.map(NonZeroU64::get),
                        page_limit(request.limit)?,
                    )
                    .await?;
                Ok(json!(page))
            }
            _ => Err(format!("Unknown method: {method}").into()),
        }
    }

    async fn mcp_status(&self) -> Value {
        let Some(mcp) = &self.mcp else {
            return json!({"enabled": false});
        };
        let status = mcp.status();
        let mounted = mcp.mounted(&self.app.agent.tape(DESKTOP_TAPE)).await;
        let servers = status.servers.into_iter().map(|server| json!({
            "name": server.name,
            "description": mcp.server_description(&server.name).map(crate::mcp_prompts::one_line),
            "transport": server.transport, "state": server.state,
            "logged_in": server.logged_in, "protocol": server.protocol,
            "tools": server.tools, "tools_total": server.tools_total.unwrap_or(0), "dropped": server.dropped,
            "prompts": server.prompts, "has_resources": server.has_resources,
            "always_loaded": server.always_loaded, "cached_at": server.cached_at,
            "changed": server.changed, "expired": server.expired, "last_error": server.last_error,
            "denied": server.denied, "retry_in_ms": server.retry_in.map(|d| d.as_millis() as u64),
            "idle_ms": server.idle.map(|d| d.as_millis() as u64),
        })).collect::<Vec<_>>();
        json!({
            "enabled": true, "configured": self.mcp_configured, "enabled_servers": status.enabled,
            "servers": servers, "mounted": mounted, "approvals": status.approvals, "sites": status.sites,
        })
    }

    fn start_turn(&self, message: SendParams, queue: Queue) -> Turn {
        let id = message.message_id;
        let _ = self
            .desktop
            .emit(json!({"event": "turn_started", "turn": id}));
        let conversation = Arc::new(DesktopConversation {
            desktop: self.desktop.clone(),
            queue,
            turn: id.clone(),
            tape: self.app.agent.tape(DESKTOP_TAPE),
        });
        let app = self.app.clone();
        let work = Box::pin(async move {
            let mut on_event = |event| conversation.run_event(event);
            app.respond(
                DESKTOP_TAPE,
                &message.text,
                Some(conversation.clone()),
                Some(&mut on_event),
            )
            .await
        });
        Turn {
            id,
            work,
            finished: watch::Sender::new(()),
        }
    }

    fn finish_turn(&self, id: &str, result: Option<Result<String, BoxError>>) {
        let cancelled = result.is_none();
        let (text, error) = match result {
            Some(Ok(text)) => (Some(text), None),
            Some(Err(error)) => (None, Some(error.to_string())),
            None => (None, None),
        };
        let _ = self.desktop.emit(json!({
            "event": "turn_finished", "turn": id, "text": text, "error": error, "cancelled": cancelled,
        }));
    }
}

struct Turn {
    id: String,
    work: Pin<Box<dyn Future<Output = Result<String, BoxError>> + Send>>,
    // Closing this channel marks the end of the turn, including on cancellation.
    finished: watch::Sender<()>,
}

struct DesktopConversation {
    desktop: Desktop,
    queue: Queue,
    turn: String,
    tape: Tape,
}

#[async_trait]
impl Conversation for DesktopConversation {
    fn next_if(&self, accept: &dyn Fn(&str) -> bool) -> Option<String> {
        let mut queue = self.queue.lock().unwrap();
        if !accept(&queue.front()?.text) {
            return None;
        }
        let message = queue.pop_front()?;
        let _ = self.desktop.emit(json!({
            "event": "interjected", "turn": self.turn, "message_id": message.message_id,
        }));
        Some(message.text)
    }

    async fn send(&self, text: &str) -> Result<(), BoxError> {
        let entry = self.tape.event(history::REPLY_EVENT, json!(text)).await?;
        self.desktop.emit(json!({
            "event": "message", "kind": "reply", "turn": self.turn, "text": text, "at": entry.at,
        }))
    }
}

impl DesktopConversation {
    fn run_event(&self, event: RunEvent) {
        let turn = &self.turn;
        let _ = self.desktop.emit(match event {
            RunEvent::Text(delta) => json!({"event": "text", "turn": turn, "delta": delta}),
            RunEvent::Reasoning(delta) => json!({"event": "reasoning", "turn": turn, "delta": delta}),
            RunEvent::ToolStart(call) => json!({
                "event": "tool_started", "turn": turn, "call_id": call.id, "name": call.name,
                "arguments": clip(&call.arguments.to_string(), 500),
            }),
            RunEvent::ToolEnd(result) => json!({
                "event": "tool_finished", "turn": turn, "call_id": result.call_id,
                "name": result.name, "is_error": result.is_error, "output": clip(&result.content, 500),
            }),
        });
    }
}

struct Request {
    id: u64,
    method: String,
    params: Value,
}

struct PendingResponse {
    id: Option<u64>,
    desktop: Desktop,
}

impl PendingResponse {
    fn complete(mut self, result: Result<Value, BoxError>) {
        self.desktop
            .respond(self.id.take().expect("request not answered yet"), result);
    }
}

impl Drop for PendingResponse {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            self.desktop
                .respond(id, Err("Desktop request interrupted".into()));
        }
    }
}

impl Request {
    fn read(line: &[u8], desktop: &Desktop) -> Option<Self> {
        let Ok(Value::Object(mut fields)) = serde_json::from_slice(line) else {
            tracing::warn!("Ignoring invalid desktop JSON without a usable request id");
            return None;
        };
        let Some(id) = fields
            .remove("id")
            .and_then(|id| id.as_u64())
            .filter(|&id| id > 0)
        else {
            tracing::warn!("Ignoring desktop request without a usable id");
            return None;
        };
        let Some(Value::String(method)) = fields.remove("method") else {
            desktop.respond(id, Err("Invalid request: method must be a string".into()));
            return None;
        };
        let params = fields.remove("params").unwrap_or_else(|| json!({}));
        Some(Self { id, method, params })
    }
}

fn decode<T: DeserializeOwned>(params: Value) -> Result<T, BoxError> {
    if !params.is_object() {
        return Err("Invalid params: expected an object".into());
    }
    // Don't echo values from malformed requests into logs or replies.
    serde_json::from_value(params).map_err(|_| "Invalid params".into())
}

fn no_params(params: Value) -> Result<(), BoxError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Empty {}
    decode::<Empty>(params)?;
    Ok(())
}

fn page_limit(limit: Option<usize>) -> Result<usize, BoxError> {
    let limit = limit.unwrap_or(50);
    if !(1..=200).contains(&limit) {
        return Err("Invalid params: limit must be between 1 and 200".into());
    }
    Ok(limit)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendParams {
    message_id: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum AnswerParams {
    Button { prompt_id: String, button: String },
    Text { prompt_id: String, text: String },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryParams {
    before: Option<NonZeroU64>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChannelParams {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelParams {
    id: NonZeroU64,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum RevokeParams {
    Key { key: String },
    All { all: bool },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpPromptsParams {
    server: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchParams {
    query: String,
    tape: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadParams {
    tape: String,
    from: Option<NonZeroU64>,
    limit: Option<usize>,
}

async fn write_line(output: &mut (impl AsyncWrite + Unpin), frame: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(frame)?;
    bytes.push(b'\n');
    output.write_all(&bytes).await?;
    output.flush().await
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
#[path = "desktop_tests.rs"]
mod tests;
