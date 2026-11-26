use std::{
    io::{self, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};

use async_trait::async_trait;
use cortana_channel_telegram::Chat;
use cortana_core::{BoxError, RunEvent, RunOptions, Tape};
use cortana_live::{ORIGIN, THREAD, Turn};
use cortana_topic::{RouteHow, TOPIC_STATE_KEY, TopicInfo, TopicState, Topics};
use serde_json::json;
use tokio::{task::JoinHandle, time};

use super::{ConvState, QueuedTurn, State, TURN_STATE_KEY, TopicStatus, activity};
use crate::{
    app::{App, CommandReply, Conversation, Interjection},
    desktop::{Desktop, REPLY_EVENT},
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

    pub(super) fn telegram_id(&self, id: &str) -> Option<i64> {
        matches!(self, Self::Telegram(_))
            .then(|| id.parse().ok())
            .flatten()
    }

    pub(super) async fn reaction(&self, id: i64, emoji: Option<&str>) {
        if let Self::Telegram(telegram) = self
            && let Err(error) = telegram.chat.react(id, emoji).await
        {
            tracing::debug!(%error, "Telegram reaction failed");
        }
    }

    pub(super) fn routed(&self, job: &QueuedTurn) {
        if let Self::Desktop(desktop) = self {
            let how = if job.command {
                json!("command")
            } else {
                json!(job.how)
            };
            let _ = desktop.emit(json!({"event": "routed", "message_id": job.id,
                "topic": job.topic_id(), "title": job.topic.title, "how": how}));
        }
    }

    pub(super) fn topic(&self, status: TopicStatus) {
        if let Self::Desktop(desktop) = self {
            let mut event = json!(status);
            event["event"] = json!("topic");
            let _ = desktop.emit(event);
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
        match self {
            Self::Desktop(desktop) => {
                let _ = desktop.emit(
                    json!({"event": "turn_started", "turn": job.id, "topic": job.topic_id()}),
                );
            }
            Self::Terminal => (),
            Self::Telegram(_) => (),
        }
    }

    pub(super) fn interjected(&self, turn: &str, job: &QueuedTurn) {
        if let Self::Desktop(desktop) = self {
            let _ = desktop.emit(
                json!({"event": "interjected", "turn": turn, "message_id": job.id,
                "topic": job.topic_id()}),
            );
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
                    "topic": job.topic_id(), "text": text, "error": error, "cancelled": result.is_none()}));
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
}

impl TurnDelivery {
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
                topic: Some(self.topic.id),
                topic_title: Some(self.topic.title.clone()),
                source: Some(PromptSource::Turn(self.job.id.clone())),
                reply_to: self.job.tg_message_id,
            };
            match app
                .owner_command(
                    &self.name,
                    self.tape.name(),
                    &self.job.text,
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
        let _conversation = app.register(self.tape.name(), self.clone());
        let mut typer = Typer::default();
        let output = app
            .agent
            .run(
                &self.tape,
                input,
                RunOptions {
                    state,
                    on_event: Some(&mut |event| self.run_event(event, stream, &mut typer)),
                },
            )
            .await;
        typer.flush().await;
        Ok(output?.text)
    }

    fn run_event(&self, event: RunEvent, stream: &Stream, typer: &mut Typer) {
        let turn = &self.job.id;
        match &self.job.surface {
            Surface::Desktop(desktop) => {
                let _ = desktop.emit(match event {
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
        let (epoch, absorbed) = {
            let state = self.conv.state.lock().unwrap();
            state.topics[&self.topic.id]
                .running
                .as_ref()
                .map_or((0, self.job.trigger_seq), |turn| {
                    (turn.reply_epoch, turn.max_absorbed_seq)
                })
        };
        let should_quote = !telegram.private
            || self.job.how == RouteHow::Moved
            || self.conv.owner_seq.load(SeqCst) > absorbed
            || clock.interleaved(self.topic.id, epoch, self.conv.reply_seq.load(SeqCst));
        let reply_to = self.job.tg_message_id.filter(|_| should_quote);
        let tagged;
        let text = if self.job.uncertain {
            tagged = format!("〔{}〕\n{text}", self.topic.title);
            &tagged
        } else {
            text
        };
        let ids = telegram.chat.send(text, reply_to).await?;
        if !ids.is_empty() {
            clock.record(&self.conv.reply_seq, self.topic.id);
            if let Err(error) = self
                .topics
                .record_reply(&self.name, self.topic.id, &ids, self.job.tg_message_id)
                .await
            {
                tracing::debug!(%error, "Could not record Telegram reply IDs");
            }
        }
        Ok(())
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
                    "text": text, "at": entry.at, "topic": self.topic.id}),
                )
            }
            Surface::Telegram(telegram) => self.telegram_reply(telegram, text).await,
            Surface::Terminal => terminal::print_message(text),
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
