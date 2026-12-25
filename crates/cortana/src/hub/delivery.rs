use std::{
    collections::HashMap,
    io::{self, Write},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};

use async_trait::async_trait;
use cortana_channel_telegram::{Chat, OutboundMedia, SentMedia};
use cortana_core::{
    BoxError, EntryKind, Error, LlmResponse, Message, RunContext, RunEvent, RunOptions, RunOutput,
    Tape, ToolContext, Usage,
};
use cortana_live::{ORIGIN, THREAD, Turn};
use cortana_topic::{TOPIC_STATE_KEY, TopicInfo, TopicState, Topics};
use serde_json::{Value, json};
use tokio::{task::JoinHandle, time};

use super::{ConvState, QueuedTurn, ResumeMode, SpaceState, TURN_STATE_KEY};
use crate::{
    app::{App, CommandReply, Conversation, Interjection, SPACE_STATE_KEY},
    approvals::PendingApprovals,
    attachments,
    channels::chat_id,
    desktop::{
        DESKTOP_TAPE, Desktop, REPLY_EVENT, TRACE_ARGUMENT_CHARS, TRACE_OUTPUT_CHARS, now,
        summarize_turn_tool, trace_excerpt,
    },
    mcp_prompts::clip,
    owner_scope::{OWNER_SPACE, OwnerScope},
    pending_work::RESUME_SOURCE,
    prompt_surface::{PromptContext, PromptSource},
    reply_context::{self, SentTarget, SentTool},
    terminal,
};

#[derive(Clone)]
pub(crate) struct TelegramSurface {
    pub(super) chat: Chat,
    pub(super) private: bool,
}

impl TelegramSurface {
    pub(super) async fn send_plain(
        &self,
        text: &str,
        quote: Option<i64>,
    ) -> Result<Vec<i64>, BoxError> {
        self.chat.send(text, quote).await
    }
}

#[derive(Clone)]
pub(crate) enum Surface {
    Desktop(Desktop),
    Telegram(TelegramSurface),
    Terminal,
}

impl Surface {
    pub(crate) fn telegram(chat: Chat, private: bool) -> Self {
        Self::Telegram(TelegramSurface { chat, private })
    }

    pub(super) async fn reaction(&self, id: i64, emoji: Option<&str>) {
        if let Self::Telegram(telegram) = self
            && let Err(error) = telegram.chat.react(id, emoji).await
        {
            tracing::debug!(%error, "Telegram reaction failed");
        }
    }

    pub(super) fn started(&self, job: &QueuedTurn) {
        if let Self::Desktop(desktop) = self {
            let _ = desktop.emit(json!({"event": "turn_started", "turn": job.id}));
        }
    }

    pub(super) fn interjected(&self, turn: &str, job: &QueuedTurn) {
        if let Self::Desktop(desktop) = self {
            let _ =
                desktop.emit(json!({"event": "interjected", "turn": turn, "message_id": job.id}));
        }
    }

    pub(super) fn finished(
        &self,
        job: &QueuedTurn,
        result: Option<&Result<String, BoxError>>,
        stream: &Stream,
    ) {
        self.finished_id(&job.id, result, stream);
    }

    pub(super) fn finished_id(
        &self,
        turn_id: &str,
        result: Option<&Result<String, BoxError>>,
        stream: &Stream,
    ) {
        match self {
            Self::Desktop(desktop) => {
                let (text, error) = match result {
                    Some(Ok(text)) => (Some(text), None),
                    Some(Err(error)) => (None, Some(error.to_string())),
                    None => (None, None),
                };
                let _ = desktop.emit(json!({"event": "turn_finished", "turn": turn_id,
                    "text": text, "error": error, "cancelled": result.is_none()}));
            }
            Self::Terminal => {
                stream.finish_terminal(result);
                if result.is_some() {
                    terminal::print_prompt();
                }
            }
            Self::Telegram(_) => (),
        }
    }
}

/// Own the reaction during routing, before a topic worker can clear it.
pub(super) struct Receipt {
    surface: Surface,
    id: Option<i64>,
}

impl Receipt {
    pub(super) fn new(surface: Surface, id: i64) -> Self {
        Self {
            surface,
            id: Some(id),
        }
    }

    pub(super) fn handoff_to_worker(&mut self) {
        self.id = None;
    }
}

impl Drop for Receipt {
    fn drop(&mut self) {
        if let Some(id) = self.id {
            let surface = self.surface.clone();
            tokio::spawn(async move {
                let _ = time::timeout(super::CLEANUP_GRACE, surface.reaction(id, None)).await;
            });
        }
    }
}

#[derive(Default)]
pub(super) struct Stream {
    streamed: AtomicBool,
    error: Mutex<Option<io::Error>>,
}

impl Stream {
    fn delta(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut error = self.error.lock().unwrap();
        if error.is_none() {
            self.streamed.store(true, SeqCst);
            let mut stdout = io::stdout().lock();
            *error = stdout
                .write_all(text.as_bytes())
                .and_then(|()| stdout.flush())
                .err();
        }
    }

    fn reset(&self) {
        let mut error = self.error.lock().unwrap();
        if self.streamed.swap(false, SeqCst) && error.is_none() {
            let mut stdout = io::stdout().lock();
            *error = writeln!(stdout).and_then(|()| stdout.flush()).err();
        }
    }

    fn finish_terminal(&self, result: Option<&Result<String, BoxError>>) {
        let mut error = self.error.lock().unwrap();
        let mut stdout = io::stdout().lock();
        let write = if self.streamed.load(SeqCst) {
            writeln!(stdout)
        } else if let Some(Ok(text)) = result {
            writeln!(stdout, "{text}")
        } else {
            Ok(())
        };
        let error = error.take().or_else(|| write.err());
        if let Some(error) = error {
            let _ = writeln!(io::stderr().lock(), "Error: {error}");
        } else if let Some(Err(error)) = result {
            let _ = writeln!(io::stderr().lock(), "Error: {error}");
        }
    }
}

#[derive(Clone)]
struct ActiveTarget {
    channel: String,
    conv: Arc<ConvState>,
    surface: Surface,
    turn_id: String,
    tg_message_id: Option<i64>,
    trigger_seq: u64,
    arrival_reply_epoch: u64,
}

impl ActiveTarget {
    fn from_job(job: &QueuedTurn) -> Self {
        Self {
            channel: job.channel.clone(),
            conv: job.conv.clone(),
            surface: job.surface.clone(),
            turn_id: job.id.clone(),
            tg_message_id: job.tg_message_id,
            trigger_seq: job.trigger_seq,
            arrival_reply_epoch: job.arrival_reply_epoch,
        }
    }
}

pub(super) struct TurnDelivery {
    app: Weak<App>,
    space: String,
    space_state: Arc<SpaceState>,
    topics: Topics,
    approvals: PendingApprovals,
    owner_scope: Arc<OwnerScope>,
    job: Arc<QueuedTurn>,
    topic: TopicInfo,
    pub(super) tape: Tape,
    active: Mutex<ActiveTarget>,
    desktop_turn: Mutex<Option<(Desktop, String)>>,
    progress: Mutex<TurnProgress>,
}

#[derive(Default)]
pub(super) struct TurnProgress {
    step: Option<ProgressStep>,
    tools: HashMap<String, time::Instant>,
}

struct ProgressStep {
    number: usize,
    started: time::Instant,
    llm_started: Option<time::Instant>,
    llm_duration_ms: Option<u64>,
    usage: Usage,
    remaining_tools: usize,
}

impl ProgressStep {
    fn write_llm_metrics(&self, frame: &mut Value) {
        if let Some(ms) = self.llm_duration_ms {
            frame["llm_duration_ms"] = json!(ms);
        }
        if self.usage != Usage::default() {
            frame["usage"] = json!(self.usage);
        }
    }
}

impl TurnProgress {
    fn take_step_finished(
        &mut self,
        turn: &str,
        status: &str,
        error: Option<&dyn std::error::Error>,
    ) -> Option<Value> {
        let step = self.step.take()?;
        self.tools.clear();
        let mut frame = json!({"event": "step_finished", "turn": turn,
            "step": step.number, "at": now(), "duration_ms": elapsed_ms(step.started), "status": status});
        step.write_llm_metrics(&mut frame);
        if let Some(error) = error {
            frame["error"] = json!(error.to_string());
        }
        Some(frame)
    }
}

fn elapsed_ms(started: time::Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

impl TurnDelivery {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        app: Weak<App>,
        space: String,
        space_state: Arc<SpaceState>,
        topics: Topics,
        approvals: PendingApprovals,
        owner_scope: Arc<OwnerScope>,
        job: Arc<QueuedTurn>,
        topic: TopicInfo,
        tape: Tape,
    ) -> Self {
        let desktop_turn = match &job.surface {
            Surface::Desktop(desktop) => Some((desktop.clone(), job.id.clone())),
            _ => None,
        };
        let active = ActiveTarget::from_job(&job);
        Self {
            app,
            space,
            space_state,
            topics,
            approvals,
            owner_scope,
            job,
            topic,
            tape,
            active: Mutex::new(active),
            desktop_turn: Mutex::new(desktop_turn),
            progress: Mutex::default(),
        }
    }

    pub(super) fn current_channel(&self) -> String {
        self.active.lock().unwrap().channel.clone()
    }

    fn close_step_for(
        &self,
        desktop: &Desktop,
        turn_id: &str,
        status: &str,
        error: Option<&dyn std::error::Error>,
    ) {
        let frame = self
            .progress
            .lock()
            .unwrap()
            .take_step_finished(turn_id, status, error);
        if let Some(frame) = frame {
            let _ = desktop.emit(frame);
        }
    }

    fn close_step(&self, status: &str, error: Option<&dyn std::error::Error>) {
        let Some((desktop, turn_id)) = self.desktop_turn.lock().unwrap().clone() else {
            return;
        };
        self.close_step_for(&desktop, &turn_id, status, error);
    }

    /// Close any step left open when the worker exits, including on cancellation.
    pub(super) fn finish_progress(&self, outcome: Option<&Result<String, BoxError>>) {
        match outcome {
            Some(Ok(_)) => self.close_step("done", None),
            Some(Err(error)) => self.close_step("error", Some(&**error)),
            None => self.close_step("interrupted", None),
        }
    }

    /// Emit the final surface completion event for whichever channel owns this turn at exit.
    pub(super) fn finish_surface(
        &self,
        outcome: Option<&Result<String, BoxError>>,
        stream: &Stream,
    ) {
        if let Some((desktop, turn_id)) = self.desktop_turn.lock().unwrap().take() {
            Surface::Desktop(desktop).finished_id(&turn_id, outcome, stream);
            return;
        }
        let target = self.active.lock().unwrap().clone();
        if matches!(target.surface, Surface::Terminal) {
            target.surface.finished_id(&target.turn_id, outcome, stream);
        }
    }

    pub(super) async fn execute(
        self: Arc<Self>,
        app: &App,
        mut turn: Option<Turn>,
        stream: &Stream,
    ) -> Result<String, BoxError> {
        let (result, run_id) = match self.answer(app, &mut turn, stream).await {
            Ok((text, run_id)) => (Ok(text), run_id),
            Err(error) => (Err(error), None),
        };
        // Seal interjections before computing reply parameters. Messages outside
        // the last model step will resume as following turns.
        {
            let mut topics = self.space_state.topics.lock().unwrap();
            if let Some(running) = topics
                .get_mut(&self.topic.id)
                .and_then(|slot| slot.running.as_mut())
            {
                running.accepting = false;
            }
        }
        let target = self.active.lock().unwrap().clone();
        if let Surface::Desktop(desktop) = &target.surface
            && let (Ok(text), Some(run_id)) = (&result, &run_id)
            && !text.trim().is_empty()
        {
            let run_id = run_id.clone();
            let history_id = desktop
                .assistant_id(self.tape.name(), move |meta| {
                    meta["run_id"] == run_id && meta["source"] != "task"
                })
                .await;
            desktop.recorded("cortana", &target.turn_id, history_id);
        }
        if let Surface::Telegram(telegram) = &target.surface {
            let formatted = match &result {
                Ok(text) if text.trim().is_empty() => return result,
                Ok(text) if self.job.command && self.job.text.trim() == "/dream" => clip(text, 601),
                Ok(text) => text.clone(),
                Err(error) => format!("Error: {error}"),
            };
            let source = if let Some(run_id) = run_id {
                reply_context::latest_assistant(&self.tape, |meta| meta["run_id"] == run_id)
                    .await
                    .filter(|(_, message)| message.tool_calls.is_empty())
                    .map(|(entry_id, _)| SentTarget::Assistant { entry_id })
            } else {
                None
            };
            if let Err(error) = self
                .telegram_reply(&target, telegram, &formatted, source)
                .await
            {
                tracing::warn!(%error, "Telegram turn reply failed");
            }
        }
        result
    }

    async fn answer(
        self: &Arc<Self>,
        app: &App,
        turn: &mut Option<Turn>,
        stream: &Stream,
    ) -> Result<(String, Option<String>), BoxError> {
        {
            let target = self.active.lock().unwrap().clone();
            if let Surface::Telegram(telegram) = &target.surface {
                self.verify_telegram_output_authorized(&target, telegram)
                    .await?;
            }
        }
        let rendered;
        let input = if self.job.command {
            let context = PromptContext {
                source: Some(PromptSource::Turn(self.job.id.clone())),
                reply_to: self.job.tg_message_id,
            };
            match app
                .owner_command(
                    &self.job.channel,
                    self.tape.name(),
                    &self.job.text,
                    &self.job.attachments,
                    Some(&**self),
                    &context,
                )
                .await?
            {
                CommandReply::Text(text) => {
                    if let Surface::Desktop(desktop) = &self.job.surface {
                        *turn = Some(app.live.turn(self.tape.name()).await);
                        let entry = self
                            .tape
                            .append(
                                EntryKind::Event {
                                    name: REPLY_EVENT.into(),
                                    data: json!(text),
                                },
                                json!({"channel": DESKTOP_TAPE}),
                            )
                            .await?;
                        let history_id = desktop.history_id(self.tape.name(), entry.id).await;
                        desktop.recorded("cortana", &self.job.id, history_id);
                    }
                    return Ok((text, None));
                }
                CommandReply::Run(text) => {
                    *turn = Some(app.live.turn(self.tape.name()).await);
                    rendered = text;
                    rendered.as_str()
                }
            }
        } else {
            &self.job.text
        };
        let state = Arc::new(serde_json::Map::from_iter([
            (ORIGIN.into(), json!(self.job.channel)),
            (THREAD.into(), json!(self.tape.name())),
            (SPACE_STATE_KEY.into(), json!(self.space)),
            (
                TOPIC_STATE_KEY.into(),
                json!(TopicState {
                    id: self.topic.id,
                    title: self.topic.title.clone(),
                    tape: self.topic.tape.clone(),
                    reply_to: self.job.tg_message_id,
                }),
            ),
            (TURN_STATE_KEY.into(), json!(self.job.id)),
        ]));
        let mut typer = Typer::default();
        let mut on_event = |event| self.run_event(event, stream, &mut typer);
        let options = RunOptions {
            state,
            on_event: Some(&mut on_event),
        };
        let mut input_meta = self.job.internal_approval.clone().unwrap_or_default();
        input_meta.insert("channel".into(), json!(self.job.channel));
        if self.job.internal_approval.is_none() {
            if self.job.channel == DESKTOP_TAPE && !self.job.command {
                input_meta.insert("message_id".into(), json!(self.job.id));
            }
            reply_context::input_metadata(
                &mut input_meta,
                self.job.tg_message_id,
                self.job.original_tg_message_id,
                self.job.reply_to.as_ref(),
            );
        }
        if let Some(display) = &self.job.display_text {
            input_meta.insert("display_text".into(), json!(display));
        }
        if let Some(files) = &self.job.display_attachments {
            input_meta.insert("display_attachments".into(), json!(files));
        }
        let output = match self.job.resume_mode {
            Some(ResumeMode::Continue {
                interrupted_tool: false,
            }) => app.agent.continue_run(&self.tape, options).await,
            Some(ResumeMode::Continue {
                interrupted_tool: true,
            }) => {
                let note = "[Cortana restart] A tool call was interrupted. Verify any side effects before repeating it, then continue the owner's request.";
                let meta = serde_json::Map::from_iter([
                    ("source".into(), json!(RESUME_SOURCE)),
                    ("channel".into(), json!(self.job.channel)),
                ]);
                app.agent
                    .run_with_meta(&self.tape, note, meta, options)
                    .await
            }
            _ => {
                app.agent
                    .run_with_meta(&self.tape, input, input_meta, options)
                    .await
            }
        };
        typer.flush().await;
        let output = output?;
        Ok((output.text, Some(output.run_id)))
    }

    fn run_event(&self, event: RunEvent, stream: &Stream, typer: &mut Typer) {
        if let Some((desktop, turn)) = self.desktop_turn.lock().unwrap().clone() {
            let (frame, finished) = {
                let mut progress = self.progress.lock().unwrap();
                let mut finish_step = false;
                let mut frame = match event {
                    RunEvent::Text(delta) => {
                        json!({"event": "text", "turn": turn, "delta": delta})
                    }
                    RunEvent::Reasoning(delta) => {
                        json!({"event": "reasoning", "turn": turn, "delta": delta})
                    }
                    RunEvent::Reset => json!({"event": "step_reset", "turn": turn}),
                    RunEvent::ToolStart(call) => {
                        let at = now();
                        progress.tools.insert(call.id.clone(), time::Instant::now());
                        let (arguments, truncated) = if call.name == "subagent" {
                            ("{}".into(), false)
                        } else {
                            trace_excerpt(&call.arguments.to_string(), TRACE_ARGUMENT_CHARS)
                        };
                        let mut frame = json!({"event": "tool_started", "turn": turn, "call_id": call.id,
                            "name": call.name, "arguments": arguments, "at": at});
                        if truncated {
                            frame["arguments_truncated"] = json!(true);
                        }
                        if let Some(summary) = summarize_turn_tool(&call.name, &call.arguments) {
                            frame["summary"] = json!(summary);
                        }
                        frame
                    }
                    RunEvent::ToolEnd(result) => {
                        let at = now();
                        let duration = progress.tools.remove(&result.call_id).map(elapsed_ms);
                        let (output, truncated) = if result.name == "subagent" {
                            (String::new(), false)
                        } else {
                            trace_excerpt(&result.content, TRACE_OUTPUT_CHARS)
                        };
                        let mut frame = json!({"event": "tool_finished", "turn": turn, "call_id": result.call_id,
                            "name": result.name, "is_error": result.is_error, "output": output, "at": at});
                        if let Some(ms) = duration {
                            frame["duration_ms"] = json!(ms);
                        }
                        if truncated {
                            frame["output_truncated"] = json!(true);
                        }
                        if let Some(step) = &mut progress.step
                            && step.remaining_tools > 0
                        {
                            step.remaining_tools -= 1;
                            if step.remaining_tools == 0 {
                                finish_step = true;
                            }
                        }
                        frame
                    }
                };
                if let Some(step) = &progress.step {
                    frame["step"] = json!(step.number);
                }
                let finished = finish_step
                    .then(|| progress.take_step_finished(&turn, "done", None))
                    .flatten();
                (frame, finished)
            };
            let _ = desktop.emit(frame);
            if let Some(finished) = finished {
                let _ = desktop.emit(finished);
            }
            return;
        }
        let target = self.active.lock().unwrap().clone();
        match &target.surface {
            Surface::Telegram(telegram) if matches!(event, RunEvent::Text(ref text) if !text.is_empty()) => {
                if self.is_telegram_output_authorized_sync(&target, telegram) {
                    typer.text(&telegram.chat);
                }
            }
            Surface::Terminal => match event {
                RunEvent::Text(text) => stream.delta(&text),
                RunEvent::Reset => stream.reset(),
                _ => (),
            },
            _ => (),
        }
    }

    fn is_telegram_output_authorized_sync(
        &self,
        target: &ActiveTarget,
        telegram: &TelegramSurface,
    ) -> bool {
        super::is_active_output_authorized_sync(
            &self.owner_scope,
            &self.space,
            &target.channel,
            &Surface::Telegram(telegram.clone()),
            &target.conv,
        )
    }

    async fn verify_telegram_output_authorized(
        &self,
        target: &ActiveTarget,
        telegram: &TelegramSurface,
    ) -> Result<(), BoxError> {
        if target.conv.is_revoked() || !telegram.chat.is_authorized() {
            return Err("Telegram delivery is no longer authorized for this chat.".into());
        }
        if self.space == OWNER_SPACE {
            let allowed = match chat_id(&target.channel) {
                Some(uid) => {
                    self.owner_scope
                        .can_share_telegram(&self.topics, uid)
                        .await?
                }
                None => false,
            };
            if !allowed {
                return Err("Telegram delivery is no longer authorized for this chat.".into());
            }
        }
        Ok(())
    }

    async fn telegram_reply(
        &self,
        target: &ActiveTarget,
        telegram: &TelegramSurface,
        text: &str,
        source: Option<SentTarget<'_>>,
    ) -> Result<(), BoxError> {
        self.verify_telegram_output_authorized(target, telegram)
            .await?;
        let mut clock = target.conv.reply_lock.lock().await;
        // Re-verify after waiting on `reply_lock` so a concurrent policy demotion or revocation
        // never leaks a queued `reply` tool call or final answer.
        if !self.is_telegram_output_authorized_sync(target, telegram) {
            return Err("Telegram delivery is no longer authorized for this chat.".into());
        }
        let ids = telegram
            .chat
            .send(text, self.telegram_quote(target, telegram, &clock))
            .await?;
        self.record_telegram_reply(target, &mut clock, &ids, source)
            .await;
        Ok(())
    }

    fn telegram_quote(
        &self,
        target: &ActiveTarget,
        telegram: &TelegramSurface,
        clock: &super::ReplyClock,
    ) -> Option<i64> {
        let (epoch, absorbed) = {
            let topics = self.space_state.topics.lock().unwrap();
            topics
                .get(&self.topic.id)
                .and_then(|slot| slot.running.as_ref())
                .map_or((target.arrival_reply_epoch, target.trigger_seq), |turn| {
                    (turn.reply_epoch, turn.max_absorbed_seq)
                })
        };
        let should_quote = (self.job.internal_approval.is_some()
            && target.channel == self.job.channel)
            || !telegram.private
            || target.conv.owner_seq.load(SeqCst) > absorbed
            || clock.interleaved(self.topic.id, epoch, target.conv.reply_seq.load(SeqCst));
        target.tg_message_id.filter(|_| should_quote)
    }

    async fn record_telegram_reply(
        &self,
        target: &ActiveTarget,
        clock: &mut super::ReplyClock,
        ids: &[i64],
        source: Option<SentTarget<'_>>,
    ) {
        if !ids.is_empty() {
            clock.record(&target.conv.reply_seq, self.topic.id);
            if let Some(source) = source {
                reply_context::record_sent(&self.tape, &target.channel, ids, source).await;
            }
            if let Err(error) = self
                .topics
                .record_reply_in(
                    &self.space,
                    &target.channel,
                    self.topic.id,
                    ids,
                    target.tg_message_id,
                )
                .await
            {
                tracing::debug!(%error, "Could not record Telegram reply IDs");
            }
        }
    }
}

#[async_trait]
impl Conversation for TurnDelivery {
    fn active_origin(&self) -> Option<String> {
        Some(self.active.lock().unwrap().channel.clone())
    }

    fn active_prompt_context(&self) -> Option<PromptContext> {
        let target = self.active.lock().unwrap();
        Some(PromptContext {
            source: Some(PromptSource::Turn(target.turn_id.clone())),
            reply_to: target.tg_message_id,
        })
    }

    fn is_surface_authorized(&self) -> bool {
        let target = self.active.lock().unwrap().clone();
        super::is_active_output_authorized_sync(
            &self.owner_scope,
            &self.space,
            &target.channel,
            &target.surface,
            &target.conv,
        )
    }

    fn interjection(&self, accept: &dyn Fn(&str) -> bool) -> Option<Interjection> {
        let mut dropped = Vec::new();
        let result = {
            let mut topics = self.space_state.topics.lock().unwrap();
            let running = topics.get_mut(&self.topic.id)?.running.as_mut()?;
            // Drop any queued interjections from Telegram channels/senders that lost authorization.
            while let Some(front) = running.pending.front() {
                if !super::is_active_output_authorized_sync(
                    &self.owner_scope,
                    &self.space,
                    &front.channel,
                    &front.surface,
                    &front.conv,
                ) || front.conv.is_revoked()
                {
                    if let Some(job) = running.pending.pop_front() {
                        dropped.push(job);
                    }
                } else {
                    break;
                }
            }
            if running
                .pending
                .front()
                .is_none_or(|front| front.conv.preserving.load(SeqCst) || !accept(&front.text))
            {
                None
            } else {
                let message = running.pending.pop_front()?;
                if message.is_owner_message()
                    && let Some(app) = self.app.upgrade()
                    && let Some(mcp) = &app.mcp
                {
                    mcp.clear_detached_tabs(self.tape.name(), Some(self.tape.name()));
                }
                let interjection = Interjection {
                    id: Some(message.id.clone()),
                    text: message.text.clone(),
                    caption: message.caption.clone(),
                    attachments: message.attachments.clone(),
                    channel: Some(message.channel.clone()),
                    tg_message_id: message.tg_message_id,
                    original_tg_message_id: message.original_tg_message_id,
                    reply_to: message.reply_to.clone(),
                    display_text: message.display_text.clone(),
                    display_attachments: message.display_attachments.clone(),
                };
                let mut active = self.active.lock().unwrap();
                let prev_channel = active.channel.clone();
                let next_channel = message.channel.clone();
                if next_channel != prev_channel {
                    if let Some((desktop, old_turn_id)) = self.desktop_turn.lock().unwrap().take() {
                        self.close_step_for(&desktop, &old_turn_id, "done", None);
                        let _ = desktop.emit(json!({
                            "event": "turn_finished",
                            "turn": old_turn_id,
                            "text": null,
                            "error": null,
                            "cancelled": false,
                        }));
                    }
                    *active = ActiveTarget::from_job(&message);
                    running.active_channel = next_channel.clone();
                    running.active_turn_id = message.id.clone();
                    running.active_surface = message.surface.clone();
                    running.reply_epoch = message.arrival_reply_epoch;
                    running.max_absorbed_seq = message.trigger_seq;
                    self.approvals.set_active_conversation(
                        self.tape.name(),
                        &self.job.id,
                        &next_channel,
                    );
                    if let Surface::Desktop(desktop) = &message.surface {
                        *self.desktop_turn.lock().unwrap() =
                            Some((desktop.clone(), message.id.clone()));
                        let _ = desktop.emit(json!({"event": "turn_started", "turn": message.id}));
                    }
                } else {
                    active.surface = message.surface.clone();
                    running.active_surface = message.surface.clone();
                    running.max_absorbed_seq = running.max_absorbed_seq.max(message.trigger_seq);
                    if let Surface::Desktop(desktop) = &message.surface
                        && !message.interjected_emitted.swap(true, SeqCst)
                    {
                        let _ = desktop.emit(json!({
                            "event": "interjected",
                            "turn": running.active_turn_id,
                            "message_id": message.id,
                        }));
                    }
                }
                let notify_desktop = prev_channel == DESKTOP_TAPE || next_channel == DESKTOP_TAPE;
                running.absorbed.push(message);
                Some((interjection, notify_desktop))
            }
        };
        if !dropped.is_empty()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                super::clear_reactions(&dropped).await;
            });
        }
        let (interjection, notify_desktop) = result?;
        if notify_desktop && let Some(app) = self.app.upgrade() {
            app.hub.notify_desktop_activity(&app);
        }
        Some(interjection)
    }

    async fn send(&self, ctx: Option<&ToolContext>, text: &str) -> Result<(), BoxError> {
        let target = self.active.lock().unwrap().clone();
        match &target.surface {
            Surface::Desktop(desktop) => {
                let mut meta = json!({"channel": DESKTOP_TAPE});
                if let Some(ctx) = ctx {
                    meta["reply_tool"] = json!(SentTool::new(ctx).await);
                }
                let entry = self
                    .tape
                    .append(
                        EntryKind::Event {
                            name: REPLY_EVENT.into(),
                            data: json!(text),
                        },
                        meta,
                    )
                    .await?;
                let mut frame = json!({"event": "message", "kind": "reply", "turn": target.turn_id,
                    "text": text, "at": entry.at});
                if let Some(id) = desktop.history_id(self.tape.name(), entry.id).await {
                    frame["history_id"] = json!(id);
                }
                desktop.emit(frame)
            }
            Surface::Telegram(telegram) => {
                let source = match ctx {
                    Some(ctx) => Some(SentTool::new(ctx).await),
                    None => None,
                };
                self.telegram_reply(
                    &target,
                    telegram,
                    text,
                    source.as_ref().map(SentTarget::Tool),
                )
                .await
            }
            Surface::Terminal => terminal::print_message(text),
        }
    }

    async fn send_file(
        &self,
        source: &SentTool,
        media: &OutboundMedia,
    ) -> Result<SentMedia, BoxError> {
        let target = self.active.lock().unwrap().clone();
        let Surface::Telegram(telegram) = &target.surface else {
            return Err("File delivery is unavailable in this conversation.".into());
        };
        self.verify_telegram_output_authorized(&target, telegram)
            .await?;
        let mut clock = target.conv.reply_lock.lock().await;
        if !self.is_telegram_output_authorized_sync(&target, telegram) {
            return Err("Telegram file delivery is no longer authorized for this chat.".into());
        }
        let sent = telegram
            .chat
            .send_media(media, self.telegram_quote(&target, telegram, &clock))
            .await?;
        self.record_telegram_reply(
            &target,
            &mut clock,
            &[sent.message_id],
            Some(SentTarget::Tool(source)),
        )
        .await;
        Ok(sent)
    }

    async fn record_initial_attachments(&self, run: &RunContext) -> Result<(), BoxError> {
        if self.job.attachments.is_empty() {
            return Ok(());
        }
        let entry = run
            .tape
            .entries()
            .await?
            .into_iter()
            .rev()
            .find(|entry| {
                entry.meta["run_id"] == run.run_id
                    && matches!(entry.kind, EntryKind::Message(Message::User(_)))
            })
            .ok_or("Missing user entry for attachments")?;
        attachments::record(
            run,
            entry.id,
            &self.job.id,
            &self.job.caption,
            &self.job.attachments,
        )
        .await
    }

    async fn on_step_start(&self, run: &RunContext) {
        let Some((desktop, turn_id)) = self.desktop_turn.lock().unwrap().clone() else {
            return;
        };
        self.close_step_for(&desktop, &turn_id, "done", None);
        // The compactor runs first. Only an anchor after the previous model response can mark this step.
        let mut compacted = false;
        if let Ok(entries) = run.tape.entries().await {
            for entry in entries
                .iter()
                .rev()
                .take_while(|entry| {
                    !matches!(entry.kind, EntryKind::Message(Message::Assistant(_)))
                        || entry.meta["source"] == "task"
                })
                .filter(|entry| entry.meta["run_id"] == run.run_id)
            {
                compacted |=
                    matches!(&entry.kind, EntryKind::Anchor { name, .. } if name == "compact");
                if matches!(entry.kind, EntryKind::Message(Message::User(_)))
                    && entry.meta["channel"] == DESKTOP_TAPE
                    && let Some(id) = entry.meta["message_id"].as_str()
                {
                    let history_id = desktop.history_id(run.tape.name(), entry.id).await;
                    desktop.recorded("owner", id, history_id);
                }
            }
        }
        let mut progress = self.progress.lock().unwrap();
        progress.step = Some(ProgressStep {
            number: run.step,
            started: time::Instant::now(),
            llm_started: None,
            llm_duration_ms: None,
            usage: Usage::default(),
            remaining_tools: 0,
        });
        let mut frame =
            json!({"event": "step_started", "turn": turn_id, "step": run.step, "at": now()});
        if compacted {
            frame["compacted"] = json!(true);
        }
        let _ = desktop.emit(frame);
    }

    fn on_llm_start(&self, _run: &RunContext) {
        if self.desktop_turn.lock().unwrap().is_some()
            && let Some(step) = &mut self.progress.lock().unwrap().step
        {
            step.llm_started = Some(time::Instant::now());
        }
    }

    fn on_llm_finished(&self, _run: &RunContext, response: &LlmResponse) {
        let Some((desktop, turn_id)) = self.desktop_turn.lock().unwrap().clone() else {
            return;
        };
        let has_tools = !response.message.tool_calls.is_empty();
        {
            let mut progress = self.progress.lock().unwrap();
            let Some(step) = &mut progress.step else {
                return;
            };
            step.llm_duration_ms = step.llm_started.map(elapsed_ms);
            step.usage = response.usage;
            step.remaining_tools = response.message.tool_calls.len();
            if has_tools && (step.llm_duration_ms.is_some() || step.usage != Usage::default()) {
                let mut frame =
                    json!({"event": "step_updated", "turn": turn_id, "step": step.number});
                step.write_llm_metrics(&mut frame);
                let _ = desktop.emit(frame);
            }
        }
        if !has_tools {
            self.close_step_for(&desktop, &turn_id, "done", None);
        }
    }

    fn on_run_end(&self, _run: &RunContext, outcome: Result<&RunOutput, &Error>) {
        match outcome {
            Ok(_) => self.close_step("done", None),
            Err(error) => self.close_step("error", Some(error)),
        }
    }
}

impl super::ReplyClock {
    fn interleaved(&self, topic: u64, epoch: u64, latest: u64) -> bool {
        latest > epoch && (self.last_replied_topic != Some(topic) || self.streak_start > epoch + 1)
    }

    fn record(&mut self, sequence: &super::AtomicU64, topic: u64) {
        let seq = sequence.fetch_add(1, SeqCst) + 1;
        if self.last_replied_topic != Some(topic) {
            self.last_replied_topic = Some(topic);
            self.streak_start = seq;
        }
    }
}

impl ConvState {
    pub(crate) async fn send_task_result(
        &self,
        topic: Option<u64>,
        send: impl Future<Output = Result<Vec<i64>, BoxError>>,
    ) -> Result<Vec<i64>, BoxError> {
        let mut clock = self.reply_lock.lock().await;
        let sent = send.await?;
        if !sent.is_empty()
            && let Some(topic) = topic
        {
            clock.record(&self.reply_seq, topic);
        }
        Ok(sent)
    }

    pub(crate) async fn send_task_file(
        &self,
        topic: Option<u64>,
        send: impl Future<Output = Result<SentMedia, BoxError>>,
    ) -> Result<SentMedia, BoxError> {
        let mut clock = self.reply_lock.lock().await;
        let sent = send.await?;
        if let Some(topic) = topic {
            clock.record(&self.reply_seq, topic);
        }
        Ok(sent)
    }
}

#[derive(Default)]
struct Typer {
    last: Option<time::Instant>,
    pending: Option<JoinHandle<()>>,
}

impl Typer {
    fn text(&mut self, chat: &Chat) {
        let now = time::Instant::now();
        if self
            .last
            .is_some_and(|last| now - last < Duration::from_secs(4))
            || self
                .pending
                .as_ref()
                .is_some_and(|task| !task.is_finished())
        {
            return;
        }
        self.last = Some(now);
        let chat = chat.clone();
        self.pending = Some(tokio::spawn(async move {
            if let Err(error) = chat.typing().await {
                tracing::debug!(%error, "Telegram typing action failed");
            }
        }));
    }

    async fn flush(&mut self) {
        if let Some(task) = &mut self.pending {
            let _ = time::timeout(Duration::from_millis(250), task).await;
        }
    }
}

impl Drop for Typer {
    fn drop(&mut self) {
        if let Some(task) = &self.pending {
            task.abort();
        }
    }
}

pub(crate) fn task_reply_id(text: &str) -> Option<u64> {
    text.strip_prefix("[Task #")?
        .split_once(']')?
        .0
        .parse()
        .ok()
}
