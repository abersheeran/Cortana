//! Per-conversation routing, turn scheduling, and cancellation.

mod delivery;

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
    time::Duration,
};

use cortana_channel_telegram::Quoted;
use cortana_core::{BoxError, EntryKind, Message, Tape};
use cortana_topic::{RouteHint, RouteHow, TopicInfo};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, Semaphore, oneshot, watch},
    task::{AbortHandle, JoinSet},
    time,
};

use crate::{CLI_TAPE, app::App};

pub(super) use delivery::{Surface, task_reply_id};

pub(super) const TURN_STATE_KEY: &str = "cortana.turn";
pub(super) const MOVE_IGNORE_FRAME: &str = "[主人把上一条移到了别的话题，请忽略]";
pub(super) const CONVERSATION_CONCURRENCY: usize = 3;
pub(super) const CLI_CONCURRENCY: usize = 1;
const CLEANUP_GRACE: Duration = Duration::from_millis(750);

#[derive(Clone, Default)]
pub(super) struct Hub(Arc<Mutex<HashMap<String, Arc<ConvState>>>>);

pub(super) struct ConvState {
    route_lock: AsyncMutex<()>,
    permits: Arc<Semaphore>,
    state: Mutex<State>,
    changed: Notify,
    owner_seq: AtomicU64,
    reply_seq: AtomicU64,
    // Serialize Telegram sends so the reply clock reflects delivery order.
    reply_lock: AsyncMutex<ReplyClock>,
}

struct State {
    surface: Option<Surface>,
    topics: HashMap<u64, TopicSlot>,
    next_is_new: bool,
    accepting: bool,
}

#[derive(Default)]
struct ReplyClock {
    last_replied_topic: Option<u64>,
    // The start of the current streak from the same topic.
    streak_start: u64,
}

#[derive(Default)]
struct TopicSlot {
    running: Option<RunningTurn>,
    inbox: VecDeque<Arc<QueuedTurn>>,
    worker_running: bool,
    paused: bool,
    generating_title: bool,
}

struct RunningTurn {
    trigger: Arc<QueuedTurn>,
    pending: VecDeque<Arc<QueuedTurn>>,
    absorbed: Vec<Arc<QueuedTurn>>,
    max_absorbed_seq: u64,
    reply_epoch: u64,
    abort_handle: AbortHandle,
    cancel_notify: watch::Receiver<()>,
    accepting: bool,
    preserve_pending: bool,
}

impl RunningTurn {
    fn receive(&mut self, job: Arc<QueuedTurn>) {
        job.surface.interjected(&self.trigger.id, &job);
        self.max_absorbed_seq = self.max_absorbed_seq.max(job.trigger_seq);
        self.pending.push_back(job);
    }
}

pub(super) struct Submission {
    pub id: String,
    pub text: String,
    pub hint: RouteHint,
    pub external: Option<External>,
    pub allow_commands: bool,
}

pub(super) struct External {
    pub message_id: i64,
    pub owner_seq: u64,
    pub quoted: Option<Quoted>,
}

impl Submission {
    pub(super) fn new(id: String, text: String, hint: RouteHint) -> Self {
        Self {
            id,
            text,
            hint,
            external: None,
            allow_commands: true,
        }
    }
}

struct QueuedTurn {
    id: String,
    text: String,
    topic: TopicInfo,
    how: RouteHow,
    uncertain: bool,
    tg_message_id: Option<i64>,
    trigger_seq: u64,
    arrival_reply_epoch: u64,
    surface: Surface,
    command: bool,
}

impl QueuedTurn {
    fn topic_id(&self) -> u64 {
        self.topic.id
    }
}

pub(super) enum StopTarget {
    All,
    Turn(String),
    Topic(u64),
}

pub(super) enum RetopicTarget {
    Topic(u64),
    New,
}

#[derive(Serialize)]
pub(super) struct TopicStatus {
    pub id: u64,
    pub title: String,
    pub state: &'static str,
    pub last_at: u64,
    pub queued: usize,
    pub turn: Option<String>,
}

#[derive(Serialize)]
struct ActiveTurn {
    turn: String,
    topic: u64,
}

impl Hub {
    pub(super) fn conversation(&self, name: &str) -> Arc<ConvState> {
        self.0
            .lock()
            .unwrap()
            .entry(name.to_owned())
            .or_insert_with(|| Arc::new(ConvState::new(name)))
            .clone()
    }

    pub(super) fn attach(&self, name: &str, surface: Surface) {
        let conv = self.conversation(name);
        let mut state = conv.state.lock().unwrap();
        state.surface = Some(surface);
        state.accepting = true;
    }

    pub(super) fn new_on_next_message(&self, name: &str) {
        self.conversation(name).state.lock().unwrap().next_is_new = true;
    }

    pub(super) async fn submit(
        &self,
        app: &Arc<App>,
        name: &str,
        submission: Submission,
    ) -> Result<(), BoxError> {
        let conv = self.conversation(name);
        let _intake = conv.route_lock.lock().await;
        let surface = conv.surface()?;
        let Submission {
            id,
            text,
            hint,
            external,
            allow_commands,
        } = submission;
        let tg_message_id = external.as_ref().map(|external| external.message_id);
        let trigger_seq = external.as_ref().map_or(0, |external| external.owner_seq);
        let arrival_reply_epoch = conv.reply_seq.load(SeqCst);

        // An OAuth callback is always handled as a conversation command.
        let command =
            (allow_commands && app.is_command(name, &text)) || app.is_login_callback(name, &text);
        if conv.has_turn(&id)
            || (!command && app.topics.lookup_routed_message(name, &id).await?.is_some())
        {
            // A retried send with an already recorded ID needs no second run.
            return Ok(());
        }
        let mut eyes = None;
        let (topic, how, uncertain) = if command {
            (
                Self::command_topic(app, name, hint).await?,
                RouteHow::Explicit,
                false,
            )
        } else {
            if let Some(id) = tg_message_id {
                eyes = Some(delivery::Receipt::new(surface.clone(), id));
                let _ =
                    time::timeout(Duration::from_secs(1), surface.reaction(id, Some("👀"))).await;
            }
            let pending_new = conv.state.lock().unwrap().next_is_new;
            let hint = if pending_new {
                RouteHint::New
            } else if matches!(hint, RouteHint::Auto)
                && let Some(quoted) = external.and_then(|external| external.quoted)
            {
                match app
                    .topics
                    .lookup_external_message(name, quoted.message_id)
                    .await?
                {
                    Some(id) => RouteHint::Topic(id),
                    None => RouteHint::Quoted { text: quoted.text },
                }
            } else {
                hint
            };
            let decision = app
                .topics
                .route_with_activity(name, &id, &text, hint, &conv.active_prompts())
                .await?;
            if pending_new {
                conv.state.lock().unwrap().next_is_new = false;
            }
            let topic = app
                .topics
                .get(name, decision.topic_id)
                .await?
                .ok_or("Routed topic is missing")?;
            (topic, decision.how, decision.uncertain)
        };
        Self::enqueue(
            app,
            name,
            &conv,
            Arc::new(QueuedTurn {
                id,
                text,
                topic,
                how,
                uncertain,
                tg_message_id,
                trigger_seq,
                arrival_reply_epoch,
                surface,
                command,
            }),
        );
        if let Some(eyes) = &mut eyes {
            eyes.handoff_to_worker();
        }
        Ok(())
    }

    async fn command_topic(app: &App, name: &str, hint: RouteHint) -> Result<TopicInfo, BoxError> {
        if let RouteHint::Topic(id) = hint {
            return app
                .topics
                .get(name, id)
                .await?
                .ok_or_else(|| format!("Unknown topic {id}").into());
        }
        Ok(app
            .topics
            .list(name, true)
            .await?
            .into_iter()
            .next()
            .unwrap_or_else(|| TopicInfo {
                id: 1,
                tape: name.to_owned(),
                title: "新话题".into(),
                has_generated_title: false,
                created_at: 0,
                last_at: 0,
                dormant: false,
            }))
    }

    fn enqueue(app: &Arc<App>, name: &str, conv: &Arc<ConvState>, job: Arc<QueuedTurn>) {
        let topic_id = job.topic_id();
        let mut state = conv.state.lock().unwrap();
        job.surface.routed(&job);
        let slot = state.topics.entry(topic_id).or_default();
        if !job.command
            && slot.inbox.is_empty()
            && let Some(running) = slot.running.as_mut().filter(|running| running.accepting)
        {
            running.receive(job.clone());
        } else {
            slot.inbox.push_back(job.clone());
            if !slot.worker_running {
                slot.worker_running = true;
                tokio::spawn(Self::worker(
                    app.clone(),
                    name.to_owned(),
                    conv.clone(),
                    topic_id,
                ));
            }
        }
        job.surface.topic(topic_status(&job.topic, Some(slot)));
        job.surface.activity(&state, app);
        conv.changed.notify_waiters();
    }

    async fn worker(app: Arc<App>, name: String, conv: Arc<ConvState>, topic_id: u64) {
        while let Some(job) = conv.front(topic_id) {
            conv.ready(topic_id).await;
            let permit = tokio::select! {
                biased;
                () = conv.front_changed(topic_id, &job) => continue,
                permit = conv.permits.clone().acquire_owned() => permit.expect("conversation semaphore stays open"),
            };
            let tape = app.agent.tape(job.topic.tape.as_str());
            let turn = if job.command {
                None
            } else {
                Some(tokio::select! {
                    biased;
                    () = conv.front_changed(topic_id, &job) => continue,
                    turn = app.live.turn(tape.name()) => turn,
                })
            };
            let (complete, cancelled) = watch::channel(());
            let (start, started) = oneshot::channel();
            let display_topic = app
                .topics
                .get(&name, topic_id)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| job.topic.clone());
            let stream = Arc::new(delivery::Stream::default());
            let work = {
                let mut state = conv.state.lock().unwrap();
                let slot = state
                    .topics
                    .get_mut(&topic_id)
                    .expect("worker owns topic slot");
                if !is_front(slot, &job) {
                    continue;
                }
                slot.inbox.pop_front();
                let active = Arc::new(delivery::TurnDelivery {
                    name: name.clone(),
                    conv: conv.clone(),
                    topics: app.topics.clone(),
                    job: job.clone(),
                    topic: display_topic.clone(),
                    tape,
                });
                let work = tokio::spawn({
                    let app = app.clone();
                    let stream = stream.clone();
                    async move {
                        started.await?;
                        active.execute(&app, turn, &stream).await
                    }
                });
                let mut running = RunningTurn {
                    trigger: job.clone(),
                    pending: VecDeque::new(),
                    absorbed: Vec::new(),
                    max_absorbed_seq: job.trigger_seq,
                    reply_epoch: job.arrival_reply_epoch,
                    abort_handle: work.abort_handle(),
                    cancel_notify: cancelled,
                    accepting: !job.command,
                    preserve_pending: false,
                };
                job.surface.started(&job);
                while running.accepting
                    && slot.inbox.front().is_some_and(|message| !message.command)
                {
                    running.receive(slot.inbox.pop_front().expect("queued message"));
                }
                slot.running = Some(running);
                job.surface.topic(topic_status(&display_topic, Some(slot)));
                job.surface.activity(&state, &app);
                let _ = start.send(());
                work
            };

            let outcome = match work.await {
                Ok(result) => Some(result),
                Err(error) if error.is_cancelled() => None,
                Err(error) => Some(Err(BoxError::from(error))),
            };
            let mut cleanup = {
                let mut state = conv.state.lock().unwrap();
                let slot = state
                    .topics
                    .get_mut(&topic_id)
                    .expect("worker owns topic slot");
                let running = slot.running.take().expect("worker has an active turn");
                let mut cleanup = running.absorbed;
                if outcome.is_some() || running.preserve_pending {
                    for message in running.pending.into_iter().rev() {
                        slot.inbox.push_front(message);
                    }
                } else {
                    cleanup.extend(running.pending);
                }
                cleanup
            };
            conv.changed.notify_waiters();

            job.surface.finished(&job, outcome.as_ref(), &stream);
            drop(permit);
            if display_topic.created_at != 0
                && let Err(error) = app.topics.touch(&name, topic_id).await
            {
                tracing::warn!(%error, "Could not record topic activity");
            }
            if !job.command
                && let Some(Ok(text)) = outcome
                && !text.trim().is_empty()
                && !display_topic.has_generated_title
            {
                Self::schedule_title(&app, &name, &conv, &job, text);
            }

            Self::emit_topic(&app, &name, &conv, &job).await;
            cleanup.push(job);
            clear_reactions(&cleanup).await;
            drop(complete);
        }
    }

    fn schedule_title(
        app: &App,
        name: &str,
        conv: &Arc<ConvState>,
        job: &Arc<QueuedTurn>,
        reply: String,
    ) {
        let topic_id = job.topic_id();
        {
            let mut state = conv.state.lock().unwrap();
            let slot = state
                .topics
                .get_mut(&topic_id)
                .expect("worker owns topic slot");
            if slot.generating_title {
                return;
            }
            slot.generating_title = true;
        }
        let topics = app.topics.clone();
        let name = name.to_owned();
        let conv = conv.clone();
        let job = job.clone();
        tokio::spawn(async move {
            let result = topics
                .generate_title(&name, topic_id, &job.text, &reply)
                .await;
            if matches!(result, Ok(Some(_)))
                && let Ok(Some(topic)) = topics.get(&name, topic_id).await
            {
                let state = conv.state.lock().unwrap();
                job.surface
                    .topic(topic_status(&topic, state.topics.get(&topic_id)));
            }
            if let Err(error) = result {
                tracing::debug!(%error, "Topic title generation failed");
            }
            if let Some(slot) = conv.state.lock().unwrap().topics.get_mut(&topic_id) {
                slot.generating_title = false;
            }
        });
    }

    async fn emit_topic(app: &App, name: &str, conv: &ConvState, job: &QueuedTurn) {
        let topic = app.topics.get(name, job.topic_id()).await.ok().flatten();
        let state = conv.state.lock().unwrap();
        job.surface.topic(topic_status(
            topic.as_ref().unwrap_or(&job.topic),
            state.topics.get(&job.topic_id()),
        ));
        job.surface.activity(&state, app);
    }

    pub(super) fn statuses(&self, name: &str) -> HashMap<u64, &'static str> {
        let conv = self.conversation(name);
        let state = conv.state.lock().unwrap();
        state
            .topics
            .iter()
            .filter_map(|(&id, slot)| {
                if slot.running.is_some() {
                    Some((id, "running"))
                } else if !slot.inbox.is_empty() {
                    Some((id, "queued"))
                } else {
                    None
                }
            })
            .collect()
    }

    pub(super) async fn topics(
        &self,
        app: &App,
        name: &str,
        include_dormant: bool,
    ) -> Result<Vec<TopicStatus>, BoxError> {
        let mut topics = app.topics.list(name, true).await?;
        let conv = self.conversation(name);
        let state = conv.state.lock().unwrap();
        if topics.is_empty()
            && let Some(slot) = state.topics.get(&1)
            && let Some(job) = slot
                .running
                .as_ref()
                .map(|turn| &turn.trigger)
                .or(slot.inbox.front())
        {
            topics.push(job.topic.clone());
        }
        Ok(topics
            .iter()
            .map(|topic| topic_status(topic, state.topics.get(&topic.id)))
            .filter(|topic| include_dormant || topic.state != "dormant")
            .collect())
    }

    pub(super) fn activity(&self, app: &App, name: &str) -> Value {
        let conv = self.conversation(name);
        activity(&conv.state.lock().unwrap(), app)
    }

    pub(super) async fn stop(&self, app: &App, name: &str, target: StopTarget) -> Vec<String> {
        let conv = self.conversation(name);
        let _intake = conv.route_lock.lock().await;
        let cancelled = conv.cancel(target);
        let ids = cancelled.ids.clone();
        Self::finish_cancelled(app, name, &conv, cancelled).await;
        ids
    }

    async fn finish_cancelled(app: &App, name: &str, conv: &ConvState, mut cancelled: Cancelled) {
        for job in &cancelled.queued {
            job.surface
                .finished(job, None, &delivery::Stream::default());
            Self::emit_topic(app, name, conv, job).await;
        }
        let _ = time::timeout(CLEANUP_GRACE, async {
            tokio::join!(clear_reactions(&cancelled.queued), async {
                for done in &mut cancelled.running {
                    let _ = done.changed().await;
                }
            });
        })
        .await;
    }

    pub(super) async fn retopic(
        &self,
        app: &Arc<App>,
        name: &str,
        message_id: &str,
        target: RetopicTarget,
    ) -> Result<TopicInfo, BoxError> {
        let conv = self.conversation(name);
        let _intake = conv.route_lock.lock().await;
        let surface = conv.surface()?;
        let original = app
            .topics
            .lookup_routed_message(name, message_id)
            .await?
            .ok_or("Unknown routed message")?;
        if let RetopicTarget::Topic(id) = target {
            let topic = app
                .topics
                .get(name, id)
                .await?
                .ok_or_else(|| format!("Unknown topic {id}"))?;
            if id == original.topic_id {
                return Ok(topic);
            }
        }
        let source = app
            .topics
            .get(name, original.topic_id)
            .await?
            .ok_or("Original topic is missing")?;
        let (_pause, queued, done) = conv.prepare_move(source.id, message_id);
        if let Some(mut done) = done {
            let _ = time::timeout(CLEANUP_GRACE, done.changed()).await;
        }
        let tape = app.agent.tape(source.tape.as_str());
        if !queued && was_recorded(&tape, message_id).await? {
            let _turn = app.live.turn(tape.name()).await;
            tape.append(
                EntryKind::Message(Message::User(MOVE_IGNORE_FRAME.into())),
                json!({"source": "retopic", "message_id": message_id}),
            )
            .await?;
        }
        let topic = match target {
            RetopicTarget::Topic(id) => {
                app.topics
                    .record_move(name, message_id, id, &original.text)
                    .await?
            }
            RetopicTarget::New => {
                app.topics
                    .move_to_new(name, message_id, &original.text)
                    .await?
            }
        };
        let tg_message_id = surface.telegram_id(message_id);
        if let Some(id) = tg_message_id {
            let _ = time::timeout(Duration::from_secs(1), surface.reaction(id, Some("👀"))).await;
        }
        {
            let state = conv.state.lock().unwrap();
            surface.topic(topic_status(&source, state.topics.get(&source.id)));
        }
        Self::enqueue(
            app,
            name,
            &conv,
            Arc::new(QueuedTurn {
                id: message_id.into(),
                text: original.text,
                topic: topic.clone(),
                how: RouteHow::Moved,
                uncertain: false,
                tg_message_id,
                trigger_seq: conv.owner_seq.load(SeqCst),
                arrival_reply_epoch: conv.reply_seq.load(SeqCst),
                surface,
                command: false,
            }),
        );
        Ok(topic)
    }

    pub(super) async fn cancel_conversation(&self, app: &App, name: &str) {
        let conv = self.conversation(name);
        conv.state.lock().unwrap().accepting = false;
        self.stop(app, name, StopTarget::All).await;
    }

    pub(super) async fn wait_idle(&self, name: &str) {
        self.conversation(name).wait_idle().await;
    }

    pub(super) async fn drain_prefix(&self, app: &Arc<App>, prefix: &str, timeout: Duration) {
        let conversations: Vec<_> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name.starts_with(prefix))
            .map(|(name, conv)| (name.clone(), conv.clone()))
            .collect();
        for (_, conv) in &conversations {
            let mut state = conv.state.lock().unwrap();
            state.accepting = false;
            state.surface = None;
        }
        if time::timeout(timeout, async {
            for (_, conv) in &conversations {
                conv.wait_idle().await;
            }
        })
        .await
        .is_err()
        {
            let mut cleanups = JoinSet::new();
            for (name, conv) in conversations {
                let cancelled = conv.cancel(StopTarget::All);
                let app = app.clone();
                cleanups.spawn(async move {
                    Self::finish_cancelled(&app, &name, &conv, cancelled).await;
                });
            }
            while cleanups.join_next().await.is_some() {}
        }
    }
}

fn activity(state: &State, app: &App) -> Value {
    let (sleeping, tasks_running) = app.live.activity();
    let mut turns: Vec<_> = state
        .topics
        .iter()
        .filter_map(|(&topic, slot)| {
            Some(ActiveTurn {
                topic,
                turn: slot.running.as_ref()?.trigger.id.clone(),
            })
        })
        .collect();
    turns.sort_unstable_by_key(|turn| turn.topic);
    let queued = state
        .topics
        .values()
        .map(|slot| slot.inbox.len())
        .sum::<usize>();
    json!({"busy": !turns.is_empty(), "queued": queued, "sleeping": sleeping,
        "tasks_running": tasks_running, "turns": turns})
}

fn topic_status(info: &TopicInfo, slot: Option<&TopicSlot>) -> TopicStatus {
    let queued = slot.map_or(0, |slot| slot.inbox.len());
    let turn = slot
        .and_then(|slot| slot.running.as_ref())
        .map(|turn| turn.trigger.id.clone());
    let state = if turn.is_some() {
        "running"
    } else if queued > 0 {
        "queued"
    } else if info.dormant {
        "dormant"
    } else {
        "idle"
    };
    TopicStatus {
        id: info.id,
        title: info.title.clone(),
        state,
        last_at: info.last_at,
        queued,
        turn,
    }
}

impl ConvState {
    fn new(name: &str) -> Self {
        Self {
            route_lock: AsyncMutex::new(()),
            permits: Arc::new(Semaphore::new(if name == CLI_TAPE {
                CLI_CONCURRENCY
            } else {
                CONVERSATION_CONCURRENCY
            })),
            state: Mutex::new(State {
                surface: None,
                topics: HashMap::new(),
                next_is_new: false,
                accepting: true,
            }),
            changed: Notify::new(),
            owner_seq: AtomicU64::new(0),
            reply_seq: AtomicU64::new(0),
            reply_lock: AsyncMutex::default(),
        }
    }

    fn surface(&self) -> Result<Surface, BoxError> {
        let state = self.state.lock().unwrap();
        if !state.accepting {
            return Err("Conversation is shutting down".into());
        }
        state
            .surface
            .clone()
            .ok_or_else(|| "Conversation is unavailable".into())
    }

    pub(super) fn owner_message(&self) -> u64 {
        self.owner_seq.fetch_add(1, SeqCst) + 1
    }

    fn has_turn(&self, id: &str) -> bool {
        self.state.lock().unwrap().topics.values().any(|slot| {
            slot.inbox.iter().any(|job| job.id == id)
                || slot.running.as_ref().is_some_and(|turn| {
                    turn.trigger.id == id
                        || turn
                            .pending
                            .iter()
                            .chain(&turn.absorbed)
                            .any(|job| job.id == id)
                })
        })
    }

    fn active_prompts(&self) -> HashMap<u64, String> {
        self.state
            .lock()
            .unwrap()
            .topics
            .iter()
            .filter_map(|(&topic, slot)| {
                let turn = slot.running.as_ref().filter(|turn| turn.accepting)?;
                Some((topic, turn.trigger.text.clone()))
            })
            .collect()
    }

    fn front(&self, topic: u64) -> Option<Arc<QueuedTurn>> {
        let mut state = self.state.lock().unwrap();
        let slot = state
            .topics
            .get_mut(&topic)
            .expect("worker owns topic slot");
        let front = slot.inbox.front().cloned();
        if front.is_none() {
            slot.worker_running = false;
            self.changed.notify_waiters();
        }
        front
    }

    async fn front_changed(&self, topic: u64, job: &Arc<QueuedTurn>) {
        loop {
            let changed = self.changed.notified();
            if !is_front(&self.state.lock().unwrap().topics[&topic], job) {
                return;
            }
            changed.await;
        }
    }

    async fn wait_idle(&self) {
        loop {
            let changed = self.changed.notified();
            if self
                .state
                .lock()
                .unwrap()
                .topics
                .values()
                .all(|slot| !slot.worker_running)
            {
                return;
            }
            changed.await;
        }
    }

    fn cancel(&self, target: StopTarget) -> Cancelled {
        let mut state = self.state.lock().unwrap();
        let mut cancelled = Cancelled::default();
        for (&id, slot) in &mut state.topics {
            if matches!(target, StopTarget::Topic(topic) if id != topic) {
                continue;
            }
            let matches =
                |job: &QueuedTurn| !matches!(&target, StopTarget::Turn(turn) if turn != &job.id);
            if let Some(running) = slot
                .running
                .as_mut()
                .filter(|running| matches(&running.trigger))
            {
                running.accepting = false;
                running.abort_handle.abort();
                cancelled.ids.push(running.trigger.id.clone());
                cancelled.running.push(running.cancel_notify.clone());
            }
            slot.inbox.retain(|job| {
                if !matches(job) {
                    return true;
                }
                cancelled.ids.push(job.id.clone());
                cancelled.queued.push(job.clone());
                false
            });
        }
        cancelled.ids.sort_unstable();
        self.changed.notify_waiters();
        cancelled
    }

    fn prepare_move(
        self: &Arc<Self>,
        topic: u64,
        message: &str,
    ) -> (PausedTopic, bool, Option<watch::Receiver<()>>) {
        let mut state = self.state.lock().unwrap();
        let slot = state.topics.entry(topic).or_default();
        slot.paused = true;
        let before = slot.inbox.len();
        slot.inbox.retain(|job| job.id != message);
        let queued = slot.inbox.len() < before;
        let mut done = None;
        if let Some(running) = slot.running.as_mut()
            && (running.trigger.id == message
                || running
                    .pending
                    .iter()
                    .chain(&running.absorbed)
                    .any(|job| job.id == message))
        {
            running.pending.retain(|job| job.id != message);
            running.accepting = false;
            running.preserve_pending = true;
            running.abort_handle.abort();
            done = Some(running.cancel_notify.clone());
        }
        self.changed.notify_waiters();
        (
            PausedTopic {
                conv: self.clone(),
                topic,
            },
            queued,
            done,
        )
    }

    async fn ready(&self, topic: u64) {
        loop {
            let changed = self.changed.notified();
            if !self.state.lock().unwrap().topics[&topic].paused {
                return;
            }
            changed.await;
        }
    }
}

fn is_front(slot: &TopicSlot, job: &Arc<QueuedTurn>) -> bool {
    !slot.paused
        && slot
            .inbox
            .front()
            .is_some_and(|front| Arc::ptr_eq(front, job))
}

#[derive(Default)]
struct Cancelled {
    ids: Vec<String>,
    queued: Vec<Arc<QueuedTurn>>,
    running: Vec<watch::Receiver<()>>,
}

struct PausedTopic {
    conv: Arc<ConvState>,
    topic: u64,
}

impl Drop for PausedTopic {
    fn drop(&mut self) {
        self.conv
            .state
            .lock()
            .unwrap()
            .topics
            .get_mut(&self.topic)
            .expect("paused topic")
            .paused = false;
        self.conv.changed.notify_waiters();
    }
}

async fn clear_reactions(jobs: &[Arc<QueuedTurn>]) {
    let mut reactions = JoinSet::new();
    for job in jobs {
        if !job.command
            && let Some(id) = job.tg_message_id
        {
            let surface = job.surface.clone();
            reactions.spawn(async move { surface.reaction(id, None).await });
        }
    }
    let _ = time::timeout(CLEANUP_GRACE, async {
        while reactions.join_next().await.is_some() {}
    })
    .await;
}

async fn was_recorded(tape: &Tape, message_id: &str) -> Result<bool, BoxError> {
    let entries = tape.entries().await?;
    let mut run = None;
    for entry in &entries {
        match &entry.kind {
            EntryKind::Event { name, data }
                if name == "topic_input" && data["message_id"] == message_id =>
            {
                run = data["run_id"].as_str().map(str::to_owned);
            }
            EntryKind::Message(Message::User(_))
                if entry.meta["source"] == "retopic" && entry.meta["message_id"] == message_id =>
            {
                run = None;
            }
            _ => (),
        }
    }
    // A run-start event alone does not prove that the kernel recorded the input.
    Ok(entries
        .iter()
        .rev()
        .take_while(|entry| {
            entry.meta["source"] != "retopic" || entry.meta["message_id"] != message_id
        })
        .any(|entry| {
            matches!(&entry.kind, EntryKind::Message(Message::User(_)))
                && (entry.meta["message_id"] == message_id
                    || run.as_deref().is_some_and(|id| entry.meta["run_id"] == id))
        }))
}
