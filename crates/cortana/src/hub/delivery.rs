use std::{
    collections::HashMap,
    io::{self, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};

use async_trait::async_trait;
use cortana_channel_telegram::{Chat, OutboundMedia, SentMedia};
use cortana_core::{
    BoxError, EntryKind, Error, LlmResponse, Message, RunContext, RunEvent, RunOptions, RunOutput,
    Tape, Usage,
};
use cortana_live::{ORIGIN, THREAD, Turn};
use cortana_topic::{TOPIC_STATE_KEY, TopicInfo, TopicState, Topics};
use serde_json::json;
use tokio::{task::JoinHandle, time};

use super::{ConvState, QueuedTurn, State, TURN_STATE_KEY, activity};
use crate::{
    app::{App, CommandReply, Conversation, Interjection},
    attachments,
    desktop::{Desktop, REPLY_EVENT, TRACE_ARGUMENT_CHARS, TRACE_OUTPUT_CHARS, now, trace_excerpt},
    mcp_prompts::clip,
    prompt_surface::{PromptContext, PromptSource},
    terminal,
};

#[derive(Clone)]
pub(crate) struct TelegramSurface {
    chat: Chat,
    private: bool,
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

    pub(super) fn activity(&self, state: &State, app: &App) {
        if let Self::Desktop(desktop) = self {
            let mut event = activity(state, app);
            event["event"] = json!("activity");
            let _ = desktop.emit(event);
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
        match self {
            Self::Desktop(desktop) => {
                let (text, error) = match result {
                    Some(Ok(text)) => (Some(text), None),
                    Some(Err(error)) => (None, Some(error.to_string())),
                    None => (None, None),
                };
                let _ = desktop.emit(json!({"event": "turn_finished", "turn": job.id,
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

pub(super) struct TurnDelivery {
    pub(super) name: String,
    pub(super) conv: Arc<ConvState>,
    pub(super) topics: Topics,
    pub(super) job: Arc<QueuedTurn>,
    pub(super) topic: TopicInfo,
    pub(super) tape: Tape,
    pub(super) progress: Mutex<TurnProgress>,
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

impl TurnProgress {
    fn take_step_finished(
        &mut self,
        turn: &str,
        status: &str,
        error: Option<&dyn std::error::Error>,
    ) -> Option<serde_json::Value> {
        let step = self.step.take()?;
        self.tools.clear();
        let mut frame = json!({"event": "step_finished", "turn": turn,
            "step": step.number, "at": now(), "duration_ms": elapsed_ms(step.started), "status": status});
        if let Some(ms) = step.llm_duration_ms {
            frame["llm_duration_ms"] = json!(ms);
        }
        if step.usage != Usage::default() {
            frame["usage"] = json!(step.usage);
        }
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
    fn close_step(&self, status: &str, error: Option<&dyn std::error::Error>) {
        let Surface::Desktop(desktop) = &self.job.surface else {
            return;
        };
        let frame = self
            .progress
            .lock()
            .unwrap()
            .take_step_finished(&self.job.id, status, error);
        if let Some(frame) = frame {
            let _ = desktop.emit(frame);
        }
    }

    /// Close any step left open when the worker exits, including on cancellation.
    pub(super) fn finish_progress(&self, outcome: Option<&Result<String, BoxError>>) {
        match outcome {
            Some(Ok(_)) => self.close_step("done", None),
            Some(Err(error)) => self.close_step("error", Some(&**error)),
            None => self.close_step("interrupted", None),
        }
    }

    pub(super) async fn execute(
        self: Arc<Self>,
        app: &App,
        mut turn: Option<Turn>,
        stream: &Stream,
    ) -> Result<String, BoxError> {
        let result = self.answer(app, &mut turn, stream).await;
        // Seal interjections before computing reply parameters. Messages outside
        // the last model step will resume as following turns.
        {
            let mut state = self.conv.state.lock().unwrap();
            if let Some(running) = state
                .topics
                .get_mut(&self.topic.id)
                .and_then(|slot| slot.running.as_mut())
            {
                running.accepting = false;
            }
        }
        if let Surface::Telegram(telegram) = &self.job.surface {
            let formatted = match &result {
                Ok(text) if text.trim().is_empty() => return result,
                Ok(text) if self.job.command && self.job.text.trim() == "/dream" => clip(text, 601),
                Ok(text) => text.clone(),
                Err(error) => format!("Error: {error}"),
            };
            if let Err(error) = self.telegram_reply(telegram, &formatted).await {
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
    ) -> Result<String, BoxError> {
        let rendered;
        let input = if self.job.command {
            let context = PromptContext {
                source: Some(PromptSource::Turn(self.job.id.clone())),
                reply_to: self.job.tg_message_id,
            };
            match app
                .owner_command(
                    &self.name,
                    self.tape.name(),
                    &self.job.text,
                    &self.job.attachments,
                    Some(&**self),
                    &context,
                )
                .await?
            {
                CommandReply::Text(text) => {
                    if matches!(self.job.surface, Surface::Desktop(_)) {
                        *turn = Some(app.live.turn(self.tape.name()).await);
                        self.tape.event(REPLY_EVENT, json!(text)).await?;
                    }
                    return Ok(text);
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
            (ORIGIN.into(), json!(self.name)),
            (THREAD.into(), json!(self.tape.name())),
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
        let output = match &self.job.internal_approval {
            Some(meta) => {
                app.agent
                    .run_with_meta(&self.tape, input, meta.clone(), options)
                    .await
            }
            None => app.agent.run(&self.tape, input, options).await,
        };
        typer.flush().await;
        Ok(output?.text)
    }

    fn run_event(&self, event: RunEvent, stream: &Stream, typer: &mut Typer) {
        let turn = &self.job.id;
        match &self.job.surface {
            Surface::Desktop(desktop) => {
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
                        RunEvent::ToolStart(call) => {
                            let at = now();
                            progress.tools.insert(call.id.clone(), time::Instant::now());
                            let (arguments, truncated) =
                                trace_excerpt(&call.arguments.to_string(), TRACE_ARGUMENT_CHARS);
                            let mut frame = json!({"event": "tool_started", "turn": turn, "call_id": call.id,
                                "name": call.name, "arguments": arguments, "at": at});
                            if truncated {
                                frame["arguments_truncated"] = json!(true);
                            }
                            frame
                        }
                        RunEvent::ToolEnd(result) => {
                            let at = now();
                            let duration = progress.tools.remove(&result.call_id).map(elapsed_ms);
                            let (output, truncated) =
                                trace_excerpt(&result.content, TRACE_OUTPUT_CHARS);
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
                        .then(|| progress.take_step_finished(turn, "done", None))
                        .flatten();
                    (frame, finished)
                };
                let _ = desktop.emit(frame);
                if let Some(finished) = finished {
                    let _ = desktop.emit(finished);
                }
            }
            Surface::Telegram(telegram) if matches!(event, RunEvent::Text(ref text) if !text.is_empty()) =>
            {
                typer.text(&telegram.chat);
            }
            Surface::Terminal => {
                if let RunEvent::Text(text) = event {
                    stream.delta(&text);
                }
            }
            _ => (),
        }
    }

    async fn telegram_reply(&self, telegram: &TelegramSurface, text: &str) -> Result<(), BoxError> {
        let mut clock = self.conv.reply_lock.lock().await;
        let ids = telegram
            .chat
            .send(text, self.telegram_quote(telegram, &clock))
            .await?;
        self.record_telegram_reply(&mut clock, &ids).await;
        Ok(())
    }

    fn telegram_quote(&self, telegram: &TelegramSurface, clock: &super::ReplyClock) -> Option<i64> {
        let (epoch, absorbed) = {
            let state = self.conv.state.lock().unwrap();
            state.topics[&self.topic.id]
                .running
                .as_ref()
                .map_or((0, self.job.trigger_seq), |turn| {
                    (turn.reply_epoch, turn.max_absorbed_seq)
                })
        };
        let should_quote = self.job.internal_approval.is_some()
            || !telegram.private
            || self.conv.owner_seq.load(SeqCst) > absorbed
            || clock.interleaved(self.topic.id, epoch, self.conv.reply_seq.load(SeqCst));
        self.job.tg_message_id.filter(|_| should_quote)
    }

    async fn record_telegram_reply(&self, clock: &mut super::ReplyClock, ids: &[i64]) {
        if !ids.is_empty() {
            clock.record(&self.conv.reply_seq, self.topic.id);
            if let Err(error) = self
                .topics
                .record_reply(&self.name, self.topic.id, ids, self.job.tg_message_id)
                .await
            {
                tracing::debug!(%error, "Could not record Telegram reply IDs");
            }
        }
    }
}

#[async_trait]
impl Conversation for TurnDelivery {
    fn interjection(&self, _: &dyn Fn(&str) -> bool) -> Option<Interjection> {
        let mut state = self.conv.state.lock().unwrap();
        let running = state.topics.get_mut(&self.topic.id)?.running.as_mut()?;
        let message = running.pending.pop_front()?;
        let interjection = Interjection {
            id: Some(message.id.clone()),
            text: message.text.clone(),
            caption: message.caption.clone(),
            attachments: message.attachments.clone(),
        };
        running.absorbed.push(message);
        Some(interjection)
    }

    async fn send(&self, text: &str) -> Result<(), BoxError> {
        match &self.job.surface {
            Surface::Desktop(desktop) => {
                let entry = self.tape.event(REPLY_EVENT, json!(text)).await?;
                desktop.emit(
                    json!({"event": "message", "kind": "reply", "turn": self.job.id,
                    "text": text, "at": entry.at}),
                )
            }
            Surface::Telegram(telegram) => self.telegram_reply(telegram, text).await,
            Surface::Terminal => terminal::print_message(text),
        }
    }

    async fn send_file(&self, media: &OutboundMedia) -> Result<SentMedia, BoxError> {
        let Surface::Telegram(telegram) = &self.job.surface else {
            return Err("File delivery is unavailable in this conversation.".into());
        };
        let mut clock = self.conv.reply_lock.lock().await;
        let sent = telegram
            .chat
            .send_media(media, self.telegram_quote(telegram, &clock))
            .await?;
        self.record_telegram_reply(&mut clock, &[sent.message_id])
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
        let Surface::Desktop(desktop) = &self.job.surface else {
            return;
        };
        self.close_step("done", None);
        // The compactor runs first. Only an anchor after the previous model response can mark this step.
        let compacted = run.tape.entries().await.is_ok_and(|entries| {
            entries.iter().rev().take_while(|entry| {
                !matches!(entry.kind, EntryKind::Message(Message::Assistant(_)))
                    || entry.meta["source"] == "task"
            }).any(|entry| entry.meta["run_id"] == run.run_id
                && matches!(&entry.kind, EntryKind::Anchor { name, .. } if name == "compact"))
        });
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
            json!({"event": "step_started", "turn": self.job.id, "step": run.step, "at": now()});
        if compacted {
            frame["compacted"] = json!(true);
        }
        let _ = desktop.emit(frame);
    }

    fn on_llm_start(&self, _run: &RunContext) {
        if matches!(self.job.surface, Surface::Desktop(_))
            && let Some(step) = &mut self.progress.lock().unwrap().step
        {
            step.llm_started = Some(time::Instant::now());
        }
    }

    fn on_llm_finished(&self, _run: &RunContext, response: &LlmResponse) {
        if !matches!(self.job.surface, Surface::Desktop(_)) {
            return;
        }
        if let Some(step) = &mut self.progress.lock().unwrap().step {
            step.llm_duration_ms = step.llm_started.map(elapsed_ms);
            step.usage = response.usage;
            step.remaining_tools = response.message.tool_calls.len();
        }
        if response.message.tool_calls.is_empty() {
            self.close_step("done", None);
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
