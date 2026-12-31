//! The desktop conversation and its newline-delimited JSON protocol.

mod history;
mod prompts;
mod records;
mod stdio;

#[cfg(test)]
use std::fs;
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    fs::{File, TryLockError},
    num::NonZeroU64,
    path::Path,
    pin::pin,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::code_agents::{CODE_AGENTS, CodeAgentId};
use cortana_channel_telegram::Reply;
use cortana_core::{BoxError, EntryKind, Message, TapeStore};
use cortana_mcp::Mcp;
use cortana_store_sqlite::{SequencedEntry, SqliteTapeStore, TapeSummary};
use cortana_topic::RouteHint;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{
    io::{self, AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot},
    task::JoinSet,
    time,
};

use crate::{
    app::App,
    attachments::{
        DesktopAttachmentInput, MAX_ATTACHMENTS_PER_MESSAGE, MAX_INLINE_BASE64, PublicAttachment,
    },
    channels::{Channels, RouterOutbox},
    config::Config,
    config_write::{ChannelError, Update},
    hub::{StopTarget, Submission, Surface},
    mcp_prompts::clip,
    owner_scope::OWNER_SPACE,
    task_progress::sanitize_task_retry,
};

pub(super) use history::{REPLY_EVENT, summarize_turn_tool};
pub(super) use prompts::DesktopPrompt;
pub(super) use stdio::{Stdin, Stdout};

pub(super) const DESKTOP_TAPE: &str = "desktop";
pub(super) const TRACE_ARGUMENT_CHARS: usize = 4_000;
pub(super) const TRACE_OUTPUT_CHARS: usize = 8_000;
const PROTOCOL: u8 = 4;
// Ten maximum-sized inline files, plus room for captions and JSON metadata.
const MAX_FRAME_BYTES: usize = MAX_ATTACHMENTS_PER_MESSAGE * MAX_INLINE_BASE64 + 1024 * 1024;

type Frames = mpsc::UnboundedReceiver<Option<Value>>;
type Commands = mpsc::UnboundedSender<(String, Value, PendingResponse)>;

#[derive(Clone)]
pub(super) struct Desktop {
    frames: mpsc::UnboundedSender<Option<Value>>,
    prompts: Arc<Mutex<prompts::Prompts>>,
    store: Arc<OnceLock<Arc<SqliteTapeStore>>>,
}

impl Desktop {
    pub(super) fn channel() -> (Self, Frames) {
        let (frames, receiver) = mpsc::unbounded_channel();
        (
            Self {
                frames,
                prompts: Arc::default(),
                store: Arc::default(),
            },
            receiver,
        )
    }

    pub(super) fn emit(&self, frame: Value) -> Result<(), BoxError> {
        self.frames
            .send(Some(frame))
            .map_err(|_| "Desktop output closed".into())
    }

    pub(super) fn notice(&self, text: &str) -> Result<(), BoxError> {
        self.emit(json!({"event": "message", "kind": "notice", "text": text, "at": now()}))
    }

    pub(super) async fn history_id(&self, tape: &str, entry_id: u64) -> Option<u64> {
        self.store
            .get()?
            .entry_sequence(tape, entry_id)
            .await
            .inspect_err(|error| tracing::warn!(%error, "Could not identify a desktop message"))
            .ok()?
    }

    pub(super) async fn assistant_id(
        &self,
        tape: &str,
        matches: impl Fn(&Value) -> bool + Send + 'static,
    ) -> Option<u64> {
        self.store
            .get()?
            .latest_sequence(tape, move |entry| {
                matches!(entry.kind, EntryKind::Message(Message::Assistant(_)))
                    && matches(&entry.meta)
            })
            .await
            .inspect_err(|error| tracing::warn!(%error, "Could not identify a desktop reply"))
            .ok()?
    }

    /// Bind a live bubble to its durable history ID, independently of turn timing.
    pub(super) fn recorded(&self, role: &str, message_id: &str, history_id: Option<u64>) {
        if let Some(id) = history_id {
            let _ = self.emit(json!({"event":"message_saved", "role":role, "message_id":message_id, "history_id":id}));
        }
    }

    pub(super) fn task_message(
        &self,
        text: &str,
        task: Option<u64>,
        task_reply_id: Option<u64>,
        history_id: Option<u64>,
    ) -> Result<(), BoxError> {
        let mut frame =
            json!({"event": "message", "kind": "task", "text": text, "at": now(), "task": task});
        if let Some(reply_id) = task_reply_id {
            frame["task_reply_id"] = json!(reply_id);
        }
        if let Some(id) = history_id {
            frame["history_id"] = json!(id);
        }
        self.emit(frame)
    }

    /// Emit a channel state change without touching the conversation queue.
    pub(super) fn channel_event(&self, mut channel: Value) {
        channel["event"] = json!("channel");
        let _ = self.emit(channel);
    }

    pub(super) fn respond(&self, id: u64, result: Result<Value, BoxError>) {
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
        cortana_platform::private_dir(dir)?;
        cortana_platform::private_options()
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
    let policy = config.code_agent_policy();
    let layerfs_status = crate::layerfs::LayerfsAvailability::probe(&config.layerfs);
    let mut status = json!({
        "protocol": PROTOCOL,
        "version": env!("CARGO_PKG_VERSION"),
        "config_path": config_path.display().to_string(),
        "data_dir": data_dir.display().to_string(),
        "timezone": config.live.offset.to_string(),
        "model": config.openai.model,
        "tape": DESKTOP_TAPE,
        "features": {
            "reply_to": true,
            "bypass": config.bypass,
            "claude_code": config.claude_code.is_some(),
            "codex": config.codex.is_some(),
            "dsh": config.dsh.is_some(),
            "code_agent": {
                "configured_default": policy.configured_default,
                "default": policy.effective_default(),
                "agents": CODE_AGENTS.iter().map(|agent| {
                    let approval = policy.approval(agent.id);
                    json!({"id":agent.id, "label":agent.label, "enabled":approval.is_some(), "approval":approval})
                }).collect::<Vec<_>>(),
                "layerfs": layerfs_status,
            },
            "files": config.files.as_ref().map(|_| config.local_policy.file_mode.name()),
            "shell": config.shell.as_ref().map(|shell| shell.approval.mode().name()),
            "mcp": config.mcp.is_some(),
            "sleep_idle_minutes": config.live.idle.as_secs() / 60,
        }
    });
    // Only advertise direct Homebrew launches that the desktop can reproduce
    // without forwarding arbitrary commands, arguments or secrets.
    if let Some(mcp) = &config.mcp {
        for server in &mcp.servers {
            if let cortana_mcp::Transport::Stdio {
                command,
                args,
                env,
                cwd,
            } = &server.transport
                && matches!(
                    command.to_str(),
                    Some("/opt/homebrew/bin/peekaboo" | "/usr/local/bin/peekaboo")
                )
                && args == &["mcp"]
                && env.is_empty()
                && cwd.is_none()
            {
                status["features"]["peekaboo"] =
                    json!({"server": server.name.as_ref(), "command": command});
                break;
            }
        }
    }
    Ok(status)
}

pub(super) struct Server {
    pub desktop: Desktop,
    pub app: Arc<App>,
    pub store: Arc<SqliteTapeStore>,
    pub status: Value,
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
        self.desktop.store.get_or_init(|| self.store.clone());
        self.app.owner_scope.warm(&self.app.topics).await;
        self.app
            .hub
            .attach(DESKTOP_TAPE, Surface::Desktop(self.desktop.clone()));
        self.app.task_progress.attach_desktop(self.desktop.clone());
        let mut ready = self.status();
        ready["event"] = json!("ready");
        self.desktop.emit(ready)?;
        if let Err(error) = self.app.hub.resume_desktop(&self.app).await {
            tracing::error!(%error, "Could not resume Desktop conversation work");
        }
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
            self.app.hub.prepare_telegram_shutdown(&self.app);
            let _ = stop_scheduler.send(());
            let (saved, (), stopped) = tokio::join!(
                self.app.hub.shutdown_conversation(&self.app, DESKTOP_TAPE),
                self.channels.shutdown(),
                scheduler,
            );
            self.app.hub.stop_titles().await;
            let (transcripts, archive) =
                tokio::join!(self.store.checkpoint(), self.app.lark.checkpoint());
            if let Err(error) = transcripts {
                tracing::warn!(%error, "Could not checkpoint transcript database on shutdown");
            }
            if let Err(error) = archive {
                tracing::warn!(%error, "Could not checkpoint Lark archive on shutdown");
            }
            if let Some(mcp) = &self.mcp {
                let _ = time::timeout_at(deadline - drain, mcp.shutdown()).await;
            }
            saved?;
            stopped?;
            Ok::<_, BoxError>(())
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
        // Keep send and stop in receive order while answers and read RPCs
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
                bytes = read_frame(input, &mut line) => {
                    if bytes? == 0 {
                        return Ok(());
                    }
                    if let Some(request) = Request::read(&line, &self.desktop) {
                        self.request(request, &commands, requests);
                    }
                    if line.capacity() > 1024 * 1024 {
                        line = Vec::new();
                    } else {
                        line.clear();
                    }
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
                if matches!(method.as_str(), "send" | "stop") {
                    let _ = commands.send((method, params, response));
                } else if method == "tasks" {
                    let server = self.clone();
                    requests.spawn(async move {
                        server.respond_tasks(params, response).await;
                    });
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
                    attachments,
                    reply_to,
                } = decode(params)?;
                if text.trim().is_empty() && attachments.is_empty() {
                    return Err("Invalid params: send text or attach a file".into());
                }
                if message_id.trim().is_empty() {
                    return Err("Invalid params: message_id must not be blank".into());
                }
                if !attachments.is_empty()
                    && let Some(files) = self
                        .app
                        .hub
                        .submitted_attachments(&self.app, DESKTOP_TAPE, &message_id)
                        .await?
                {
                    return Ok(attachment_result(files));
                }
                let scope = self
                    .app
                    .owner_scope
                    .resolve_desktop(&self.app.topics, self.app.store.as_ref())
                    .await?;
                let mut submission = Submission::new(message_id, text, RouteHint::Auto);
                if let Some(seq) = reply_to {
                    if attachments.is_empty()
                        && (submission.caption.trim() == "/stop"
                            || self.app.is_command(DESKTOP_TAPE, &submission.caption, &[]))
                    {
                        return Err("使用应用命令前，请先取消回复。".into());
                    }
                    let unavailable = "找不到可回复的原消息，请取消回复或重新选择。";
                    let tape = self
                        .store
                        .tape_for_sequence(seq.get())
                        .await?
                        .ok_or(unavailable)?;
                    let topic = self
                        .app
                        .topics
                        .find_by_tape(&scope.space, &tape)
                        .await?
                        .ok_or(unavailable)?;
                    let entries = self.store.entries_for_tapes(&[tape]).await?;
                    let row = entries
                        .iter()
                        .find(|row| row.seq == seq.get())
                        .ok_or(unavailable)?;
                    let deliveries = self.load_task_deliveries(std::slice::from_ref(row)).await?;
                    let target =
                        history::reply_target(&entries, &deliveries, row).ok_or(unavailable)?;
                    submission.hint = RouteHint::Topic(topic.id);
                    submission.desktop_reply = Some(target);
                }
                submission.attachments = self.app.attachments.desktop(attachments).await?;
                let response = attachment_result(
                    submission
                        .attachments
                        .iter()
                        .map(|attachment| attachment.info.clone())
                        .collect(),
                );
                self.app
                    .hub
                    .submit_in_scope(&self.app, scope, submission)
                    .await?;
                Ok(response)
            }
            "stop" => {
                let StopParams { turn } = decode(params)?;
                let target = turn.map_or(StopTarget::All, StopTarget::Turn);
                let stopped = self.app.hub.stop(&self.app, DESKTOP_TAPE, target).await;
                Ok(json!({"stopped": stopped}))
            }
            "history" => {
                let request = decode::<HistoryParams>(params)?;
                let limit = page_limit(request.limit)?;
                let tapes = self.desktop_history_tapes().await?;
                let entries = self.store.entries_for_tapes(&tapes).await?;
                let deliveries = self.load_task_deliveries(&entries).await?;
                Ok(history::history_for_channel(
                    &entries,
                    Some(DESKTOP_TAPE),
                    &deliveries,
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
            "task_trace" => {
                let request = decode::<TaskTraceParams>(params)?;
                let entries = self
                    .app
                    .agent
                    .tape(cortana_live::task_tape(request.id.get()))
                    .entries()
                    .await?;
                Ok(history::task_trace(
                    &entries,
                    request.reply_id.map(NonZeroU64::get),
                    request.only_if_single,
                ))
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
            "code_sessions" => {
                no_params(params)?;
                let dispatcher = &self.app.code_agents;
                let mut sessions = Vec::new();
                let mut agents = Vec::new();
                for agent in CODE_AGENTS {
                    let enabled = dispatcher.policy.approval(agent.id).is_some();
                    agents.push(json!({"id":agent.id, "label":agent.label, "enabled":enabled}));
                    if enabled {
                        for mut session in dispatcher.sessions(agent.id).await? {
                            session["agent"] = json!(agent.id);
                            session["agent_label"] = json!(agent.label);
                            sessions.push(session);
                        }
                    }
                }
                sessions.sort_by_key(|s| std::cmp::Reverse(s["last_used"].as_u64()));
                let default = dispatcher.policy.effective_default();
                Ok(
                    json!({"enabled":default.is_some(), "default_agent":default, "agents":agents, "sessions":sessions}),
                )
            }
            "claude_sessions" => {
                no_params(params)?;
                let dispatcher = &self.app.code_agents;
                let enabled = dispatcher
                    .policy
                    .approval(CodeAgentId::ClaudeCode)
                    .is_some();
                let sessions = dispatcher.sessions(CodeAgentId::ClaudeCode).await?;
                Ok(json!({"enabled": enabled, "sessions": sessions}))
            }
            "mcp_status" => {
                no_params(params)?;
                self.mcp_status().await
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
                Ok(json!({"tapes": logical_tapes(self.store.transcript_tapes().await?)}))
            }
            "transcript_search" => {
                let request = decode::<SearchParams>(params)?;
                let limit = page_limit(request.limit)?;
                let tapes = match &request.tape {
                    Some(tape) => Some(self.conversation_tapes(tape).await?),
                    None => None,
                };
                let mut hits = self
                    .store
                    .search_records_for_tapes(
                        &request.query,
                        tapes.as_deref(),
                        Some(LEDGER_SUFFIX),
                        limit,
                        records::search_record_hits,
                    )
                    .await?;
                for hit in &mut hits {
                    let Some(name) = logical_tape(&hit.tape) else {
                        continue;
                    };
                    hit.tape.truncate(name.len());
                }
                Ok(json!({"hits": hits}))
            }
            "transcript_read" => {
                let request = decode::<ReadParams>(params)?;
                let limit = page_limit(request.limit)?;
                let tapes = self.conversation_tapes(&request.tape).await?;
                let window = self
                    .store
                    .record_window_for_tapes(
                        &tapes,
                        request.from.map(NonZeroU64::get),
                        request.before.map(NonZeroU64::get),
                        request.around.map(NonZeroU64::get),
                        limit,
                        records::RECORD_LOOKAHEAD,
                    )
                    .await?;
                Ok(records::project_window(window))
            }
            _ => Err(format!("Unknown method: {method}").into()),
        }
    }

    async fn respond_tasks(&self, params: Value, mut response: PendingResponse) {
        if let Err(error) = no_params(params) {
            response.complete(Err(error));
            return;
        }
        let Some(request_id) = response.id else {
            return;
        };
        const MAX_ATTEMPTS: usize = 3;
        for attempt in 0..MAX_ATTEMPTS {
            let end_version = self.app.task_progress.end_version();
            let tasks = match self.app.live.tasks(&*self.outbox, &self.app.agent).await {
                Ok(tasks) => tasks,
                Err(error) => {
                    response.complete(Err(error));
                    return;
                }
            };
            let force = attempt + 1 == MAX_ATTEMPTS;
            let emitted = self.app.task_progress.try_emit_tasks_snapshot(
                &self.desktop,
                request_id,
                end_version,
                force,
                |seq, mut active| {
                    let mut items = Vec::with_capacity(tasks.len() + active.len());
                    for task in tasks {
                        let live = active.remove(&task.id);
                        let running = live.is_some()
                            || (task.running && self.app.live.is_task_running(task.id));
                        if task.running
                            && !running
                            && task.every_minutes.is_none()
                            && !task.pending_delivery
                            && task.retry.is_none()
                        {
                            // One-shot task finished and was deleted while reading disk state.
                            continue;
                        }
                        let mut item = json!({
                            "id": task.id, "origin": task.origin, "prompt": task.prompt,
                            "start": task.start, "every_minutes": task.every_minutes, "created": task.created,
                            "next": task.next, "running": running, "cancellable": task.cancellable,
                            "pending_delivery": task.pending_delivery,
                            "has_history": task.has_history || live.is_some(),
                        });
                        if let Some(snapshot) = live {
                            item["active_run"] = json!(snapshot.active_run);
                        }
                        if let Some(retry) = task.retry.filter(|_| !running && !task.pending_delivery) {
                            item["retry"] = json!(sanitize_task_retry(retry));
                        }
                        items.push(item);
                    }
                    // Include any task that started executing between `live.tasks()` and `emit_tasks_snapshot()`.
                    let mut extra: Vec<_> = active.into_values().collect();
                    extra.sort_by_key(|snapshot| (snapshot.info.next, snapshot.info.id));
                    for snapshot in extra {
                        let info = snapshot.info;
                        items.push(json!({
                            "id": info.id, "origin": info.origin, "prompt": info.prompt,
                            "start": info.start, "every_minutes": info.every_minutes, "created": info.created,
                            "next": info.next, "running": true, "cancellable": info.cancellable,
                            "pending_delivery": false, "has_history": true,
                            "active_run": snapshot.active_run,
                        }));
                    }
                    json!({"seq": seq, "tasks": items})
                },
            );
            if emitted {
                response.id = None;
                return;
            }
        }
    }

    async fn desktop_history_tapes(&self) -> Result<Vec<String>, BoxError> {
        let mut tapes = Vec::new();
        let mut seen = HashSet::new();
        let mut push = |name: String| {
            if seen.insert(name.clone()) {
                tapes.push(name);
            }
        };
        let has_owner = self.app.owner_scope.has_owner_ledger(&*self.store).await?;
        for tape in self.store.tapes().await? {
            if logical_tape(&tape.name) == Some(DESKTOP_TAPE)
                || (has_owner && logical_tape(&tape.name) == Some(OWNER_SPACE))
            {
                push(tape.name);
            }
        }
        push(format!("{DESKTOP_TAPE}{LEDGER_SUFFIX}"));
        if has_owner {
            push(format!("{OWNER_SPACE}{LEDGER_SUFFIX}"));
            for (_, tape) in self.app.topics.all_topic_tapes(OWNER_SPACE).await? {
                push(tape);
            }
        }
        Ok(tapes)
    }

    async fn load_task_deliveries(
        &self,
        entries: &[SequencedEntry],
    ) -> Result<history::TaskDeliveries, BoxError> {
        let mut task_ids = HashSet::new();
        for row in entries {
            if let Some(id) = history::task_entry_id(&row.entry) {
                task_ids.insert(id);
            }
        }
        let mut deliveries = history::TaskDeliveries::default();
        for id in task_ids {
            let task_entries = self.store.read(&cortana_live::task_tape(id)).await?;
            deliveries.record_task_tape(id, &task_entries);
        }
        Ok(deliveries)
    }

    async fn conversation_tapes(&self, name: &str) -> Result<Vec<String>, BoxError> {
        if logical_tape(name) != Some(name) {
            return Err("Invalid params: expected a conversation name".into());
        }
        Ok(self
            .store
            .tapes()
            .await?
            .into_iter()
            .map(|tape| tape.name)
            .filter(|tape| logical_tape(tape) == Some(name))
            .collect())
    }

    async fn mcp_status(&self) -> Result<Value, BoxError> {
        let Some(mcp) = &self.mcp else {
            return Ok(json!({"enabled": false}));
        };
        let status = mcp.status();
        let mounted = self.app.conversation_mounts(mcp, DESKTOP_TAPE).await?;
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
        Ok(json!({
            "enabled": true, "configured": self.mcp_configured, "enabled_servers": status.enabled,
            "servers": servers, "mounted": mounted, "approvals": status.approvals, "sites": status.sites,
        }))
    }
}

const LEDGER_SUFFIX: &str = "~topics";

fn logical_tape(name: &str) -> Option<&str> {
    if name.is_empty() || name.ends_with(LEDGER_SUFFIX) {
        return None;
    }
    match name.rsplit_once("~t") {
        Some((root, id))
            if !root.is_empty()
                && !id.is_empty()
                && id.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            Some(root)
        }
        _ => Some(name),
    }
}

fn logical_tapes(tapes: Vec<TapeSummary>) -> Vec<TapeSummary> {
    let mut conversations: HashMap<String, TapeSummary> = HashMap::new();
    for mut tape in tapes {
        let Some(name) = logical_tape(&tape.name) else {
            continue;
        };
        tape.name.truncate(name.len());
        conversations
            .entry(tape.name.clone())
            .and_modify(|conversation| {
                conversation.entries += tape.entries;
                conversation.first_at = conversation.first_at.min(tape.first_at);
                conversation.last_at = conversation.last_at.max(tape.last_at);
            })
            .or_insert(tape);
    }
    let mut conversations = conversations.into_values().collect::<Vec<_>>();
    conversations
        .sort_unstable_by(|a, b| (Reverse(a.last_at), &a.name).cmp(&(Reverse(b.last_at), &b.name)));
    conversations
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
    reply_to: Option<NonZeroU64>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    attachments: Vec<DesktopAttachmentInput>,
}

fn attachment_result(files: Vec<PublicAttachment>) -> Value {
    if files.is_empty() {
        json!({})
    } else {
        json!({"attachments": files})
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StopParams {
    turn: Option<String>,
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
#[serde(deny_unknown_fields)]
struct TaskTraceParams {
    id: NonZeroU64,
    reply_id: Option<NonZeroU64>,
    #[serde(default)]
    only_if_single: bool,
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
    before: Option<NonZeroU64>,
    around: Option<NonZeroU64>,
    limit: Option<usize>,
}

async fn read_frame(
    input: &mut (impl AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
) -> io::Result<usize> {
    // read_until retains bytes across cancellation by select. Recompute the allowance
    // from the retained prefix each time to keep the bound across activity ticks.
    let remaining = MAX_FRAME_BYTES + 1 - line.len();
    input.take(remaining as u64).read_until(b'\n', line).await?;
    if line.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Desktop request exceeded the protocol line limit",
        ));
    }
    Ok(line.len())
}

async fn write_line(output: &mut (impl AsyncWrite + Unpin), frame: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(frame)?;
    bytes.push(b'\n');
    output.write_all(&bytes).await?;
    output.flush().await
}

pub(super) fn trace_excerpt(text: &str, limit: usize) -> (String, bool) {
    let excerpt = clip(text, limit);
    let truncated = excerpt != text;
    (excerpt, truncated)
}

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
#[path = "desktop_tests.rs"]
mod tests;
