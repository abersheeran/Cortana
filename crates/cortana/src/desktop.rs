//! The desktop conversation and its newline-delimited JSON protocol.

mod history;
mod prompts;
mod stdio;

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    num::NonZeroU64,
    path::Path,
    pin::pin,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use cortana_channel_telegram::Reply;
use cortana_claude_code::ClaudeCode;
use cortana_core::BoxError;
use cortana_mcp::Mcp;
use cortana_store_sqlite::SqliteTapeStore;
use cortana_topic::RouteHint;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{
    io::{self, AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot},
    task::JoinSet,
    time,
};

use crate::{
    app::App,
    channels::{Channels, RouterOutbox},
    config::{Config, ShellApproval},
    config_write::{ChannelError, Update},
    hub::{RetopicTarget, StopTarget, Submission, Surface},
};

pub(super) use history::REPLY_EVENT;
pub(super) use prompts::DesktopPrompt;
pub(super) use stdio::{Stdin, Stdout};

pub(super) const DESKTOP_TAPE: &str = "desktop";
const PROTOCOL: u8 = 3;

type Frames = mpsc::UnboundedReceiver<Option<Value>>;
type Commands = mpsc::UnboundedSender<(String, Value, PendingResponse)>;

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

    pub(super) fn emit(&self, frame: Value) -> Result<(), BoxError> {
        self.frames
            .send(Some(frame))
            .map_err(|_| "Desktop output closed".into())
    }

    pub(super) fn notice(&self, text: &str, topic: Option<u64>) -> Result<(), BoxError> {
        self.emit(json!({"event": "message", "kind": "notice", "text": text, "at": now(), "topic": topic}))
    }

    pub(super) fn task_message(
        &self,
        text: &str,
        topic: Option<u64>,
        task: Option<u64>,
    ) -> Result<(), BoxError> {
        self.emit(
            json!({"event": "message", "kind": "task", "text": text, "at": now(),
            "topic": topic, "task": task}),
        )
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
        "protocol": PROTOCOL,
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
        self.app
            .hub
            .attach(DESKTOP_TAPE, Surface::Desktop(self.desktop.clone()));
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
        let mut output_finished = false;
        let result = tokio::select! {
            biased;
            () = shutdown => Ok(()),
            result = &mut writer => {
                output_finished = true;
                result.map_err(BoxError::from)
            }
            result = self.drive(&mut input, &mut requests) => result,
        };
        let deadline = time::Instant::now() + Duration::from_secs(12);
        let drain = Duration::from_millis(250);
        let mut close = pin!(async {
            requests.shutdown().await;
            self.app
                .hub
                .cancel_conversation(&self.app, DESKTOP_TAPE)
                .await;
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
    ) -> Result<(), BoxError> {
        // Keep send, stop and retopic in receive order while answers and read RPCs
        // remain available during a slow route decision.
        let (commands, mut inbox) = mpsc::unbounded_channel::<(String, Value, PendingResponse)>();
        let server = self.clone();
        requests.spawn(async move {
            while let Some((method, params, response)) = inbox.recv().await {
                response.complete(server.data_request(&method, params).await);
            }
        });
        let mut line = Vec::new();
        let mut tick = time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
        let mut previous = Value::Null;
        loop {
            tokio::select! {
                bytes = input.read_until(b'\n', &mut line) => {
                    if bytes? == 0 {
                        return Ok(());
                    }
                    if let Some(request) = Request::read(&line, &self.desktop) {
                        self.request(request, &commands, requests);
                    }
                    line.clear();
                }
                _ = tick.tick() => {
                    let mut activity = self.app.hub.activity(&self.app, DESKTOP_TAPE);
                    if activity != previous {
                        previous = activity.clone();
                        activity["event"] = json!("activity");
                        let _ = self.desktop.emit(activity);
                    }
                }
                Some(result) = requests.join_next() => {
                    if let Err(error) = result {
                        tracing::error!(%error, "Desktop request failed");
                    }
                }
            }
        }
    }

    fn request(
        self: &Arc<Self>,
        request: Request,
        commands: &Commands,
        requests: &mut JoinSet<()>,
    ) {
        let Request { id, method, params } = request;
        let result = match method.as_str() {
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
            "state" => no_params(params).map(|()| self.app.hub.activity(&self.app, DESKTOP_TAPE)),
            "status" => no_params(params).map(|()| self.status()),
            _ => {
                let response = PendingResponse {
                    id: Some(id),
                    desktop: self.desktop.clone(),
                };
                if matches!(method.as_str(), "send" | "stop" | "retopic") {
                    let _ = commands.send((method, params, response));
                } else {
                    let server = self.clone();
                    requests.spawn(async move {
                        response.complete(server.data_request(&method, params).await);
                    });
                }
                return;
            }
        };
        self.desktop.respond(id, result);
    }

    async fn data_request(&self, method: &str, params: Value) -> Result<Value, BoxError> {
        match method {
            "send" => {
                let SendParams {
                    message_id,
                    text,
                    topic,
                } = decode(params)?;
                if text.trim().is_empty() {
                    return Err("Invalid params: text must not be blank".into());
                }
                if message_id.trim().is_empty() {
                    return Err("Invalid params: message_id must not be blank".into());
                }
                let hint = match topic {
                    None | Some(TopicParam::Name(TopicName::Auto)) => RouteHint::Auto,
                    Some(TopicParam::Name(TopicName::New)) => RouteHint::New,
                    Some(TopicParam::Id(id)) => RouteHint::Topic(id),
                };
                self.app
                    .hub
                    .submit(
                        &self.app,
                        DESKTOP_TAPE,
                        Submission::new(message_id, text, hint),
                    )
                    .await?;
                Ok(json!({}))
            }
            "stop" => {
                let StopParams { turn, topic } = decode(params)?;
                let target = match (turn, topic) {
                    (Some(_), Some(_)) => return Err("Invalid params: supply turn or topic".into()),
                    (Some(turn), None) => StopTarget::Turn(turn),
                    (None, Some(topic)) => StopTarget::Topic(topic),
                    (None, None) => StopTarget::All,
                };
                let stopped = self.app.hub.stop(&self.app, DESKTOP_TAPE, target).await;
                Ok(json!({"stopped": stopped}))
            }
            "topics" => {
                let TopicsParams { include_dormant } = decode(params)?;
                let topics = self
                    .app
                    .hub
                    .topics(&self.app, DESKTOP_TAPE, include_dormant)
                    .await?;
                Ok(json!({"topics": topics}))
            }
            "retopic" => {
                let RetopicParams { message_id, topic } = decode(params)?;
                let target = match topic {
                    TopicParam::Id(id) => RetopicTarget::Topic(id),
                    TopicParam::Name(TopicName::New) => RetopicTarget::New,
                    TopicParam::Name(TopicName::Auto) => {
                        return Err("Invalid params: supply a topic ID or new".into());
                    }
                };
                let topic = self
                    .app
                    .hub
                    .retopic(&self.app, DESKTOP_TAPE, &message_id, target)
                    .await?;
                Ok(json!({"topic": topic.id, "title": topic.title}))
            }
            "history" => {
                let request = decode::<HistoryParams>(params)?;
                let limit = page_limit(request.limit)?;
                let topics = match request.topic {
                    Some(id) => {
                        let info = self
                            .app
                            .topics
                            .get(DESKTOP_TAPE, id)
                            .await?
                            .ok_or_else(|| format!("Unknown topic {id}"))?;
                        vec![(id, info.tape)]
                    }
                    None => self.app.topics.all_topic_tapes(DESKTOP_TAPE).await?,
                };
                let tapes = topics
                    .iter()
                    .map(|(_, tape)| tape.clone())
                    .collect::<Vec<_>>();
                let entries = self.store.entries_for_tapes(&tapes).await?;
                Ok(history::history(
                    &topics,
                    &entries,
                    request.before.map(NonZeroU64::get),
                    limit,
                ))
            }
            "sleep" => {
                no_params(params)?;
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
                let tasks = self.app.live.tasks(&*self.outbox, &self.app.agent).await?;
                let mut items = Vec::with_capacity(tasks.len());
                for task in tasks {
                    let topic = self
                        .app
                        .topics
                        .find_by_tape(&task.origin, task.thread.as_deref().unwrap_or(&task.origin))
                        .await?;
                    let mut item = serde_json::to_value(task)?;
                    item["topic"] = json!(topic.as_ref().map(|info| info.id));
                    item["topic_title"] = json!(topic.map(|info| info.title));
                    items.push(item);
                }
                Ok(json!({"tasks": items}))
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
                let TopicParams { topic } = decode(params)?;
                let tape = match topic {
                    Some(id) => {
                        self.app
                            .topics
                            .get(DESKTOP_TAPE, id)
                            .await?
                            .ok_or_else(|| format!("Unknown topic {id}"))?
                            .tape
                    }
                    None => self
                        .app
                        .topics
                        .list(DESKTOP_TAPE, true)
                        .await?
                        .into_iter()
                        .next()
                        .map_or_else(|| DESKTOP_TAPE.to_owned(), |topic| topic.tape),
                };
                Ok(self.mcp_status(&tape).await)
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

    async fn mcp_status(&self, tape: &str) -> Value {
        let Some(mcp) = &self.mcp else {
            return json!({"enabled": false});
        };
        let status = mcp.status();
        let mounted = mcp.mounted(&self.app.agent.tape(tape)).await;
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
    topic: Option<TopicParam>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TopicParam {
    Id(u64),
    Name(TopicName),
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum TopicName {
    Auto,
    New,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RetopicParams {
    message_id: String,
    topic: TopicParam,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StopParams {
    turn: Option<String>,
    topic: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TopicsParams {
    #[serde(default)]
    include_dormant: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TopicParams {
    topic: Option<u64>,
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
    topic: Option<u64>,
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
