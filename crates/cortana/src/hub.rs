//! Per-conversation routing, turn scheduling, and cancellation.

mod delivery;
#[cfg(test)]
#[path = "hub_tests.rs"]
mod tests;

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
    time::Duration,
};

use cortana_channel_telegram::Quoted;
use cortana_core::{BoxError, EntryKind};
use cortana_topic::{RouteHint, TopicActivity, TopicInfo};
use serde_json::{Map, Value, json};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, Semaphore, oneshot, watch},
    task::{AbortHandle, JoinSet},
    time,
};

use crate::{
    CLI_TAPE,
    app::App,
    approvals::ApprovalUpdate,
    attachments::{self, Attachment, PublicAttachment},
};

pub(super) use delivery::{Surface, task_reply_id};

pub(super) const TURN_STATE_KEY: &str = "cortana.turn";
pub(super) use cortana_store_sqlite::MOVE_IGNORE_FRAME;
pub(super) const CLI_CONCURRENCY: usize = 1;
const CLEANUP_GRACE: Duration = Duration::from_millis(750);

#[derive(Clone, Default)]
pub(super) struct Hub(Arc<Mutex<HashMap<String, Arc<ConvState>>>>);

/// A conversation topic with a running or queued turn in this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActiveConversationWork {
    /// Conversation containing the topic.
    pub conversation: String,
    /// Topic ID within the conversation.
    pub topic_id: u64,
    /// Tape that records the topic's turns.
    pub tape: String,
    /// Topic title captured when the turn started or was queued.
    pub title: String,
    /// Whether the turn is `running` or `queued`.
    pub status: &'static str,
    /// Owner caption or input text, empty when no owner message is available.
    pub request: String,
}

pub(super) struct ConvState {
    route_lock: AsyncMutex<()>,
    permits: Option<Arc<Semaphore>>,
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
    generating_title: bool,
}

struct RunningTurn {
    trigger: Arc<QueuedTurn>,
    title: String,
    pending: VecDeque<Arc<QueuedTurn>>,
    absorbed: Vec<Arc<QueuedTurn>>,
    max_absorbed_seq: u64,
    reply_epoch: u64,
    abort_handle: AbortHandle,
    cancel_notify: watch::Receiver<()>,
    accepting: bool,
    cancelled: bool,
}

impl RunningTurn {
    fn owner_request(&self) -> Option<&str> {
        self.trigger.owner_request().or_else(|| {
            self.pending
                .iter()
                .rev()
                .chain(self.absorbed.iter().rev())
                .find_map(|job| job.owner_request())
        })
    }

    fn receive(&mut self, job: Arc<QueuedTurn>) {
        job.surface.interjected(&self.trigger.id, &job);
        self.max_absorbed_seq = self.max_absorbed_seq.max(job.trigger_seq);
        self.pending.push_back(job);
    }
}

pub(super) struct Submission {
    pub id: String,
    pub caption: String,
    pub attachments: Vec<Attachment>,
    pub hint: RouteHint,
    pub external: Option<External>,
}

pub(super) struct External {
    pub message_id: i64,
    pub owner_seq: u64,
    pub quoted: Option<Quoted>,
}

impl Submission {
    pub(super) fn new(id: String, caption: String, hint: RouteHint) -> Self {
        Self {
            id,
            caption,
            attachments: Vec::new(),
            hint,
            external: None,
        }
    }
}

struct QueuedTurn {
    id: String,
    text: String,
    caption: String,
    attachments: Vec<Attachment>,
    topic: TopicInfo,
    tg_message_id: Option<i64>,
    trigger_seq: u64,
    arrival_reply_epoch: u64,
    surface: Surface,
    command: bool,
    internal_approval: Option<Map<String, Value>>,
}

impl QueuedTurn {
    fn topic_id(&self) -> u64 {
        self.topic.id
    }

    fn is_owner_message(&self) -> bool {
        !self.command && self.internal_approval.is_none()
    }

    fn owner_request(&self) -> Option<&str> {
        if !self.is_owner_message() {
            return None;
        }
        Some(if self.caption.trim().is_empty() {
            &self.text
        } else {
            &self.caption
        })
    }
}

pub(super) enum StopTarget {
    All,
    Turn(String),
    Topic(u64),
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

    pub(super) fn with_approval_surface<T>(
        &self,
        name: &str,
        fallback: Surface,
        reserve: impl FnOnce() -> T,
    ) -> Option<T> {
        let conv = self.conversation(name);
        let mut state = conv.state.lock().unwrap();
        if !state.accepting {
            return None;
        }
        // A recovered Telegram task can open a card before the first inbound message.
        state.surface.get_or_insert(fallback);
        Some(reserve())
    }

    pub(super) fn resume_prefix(&self, prefix: &str) {
        for (name, conv) in self.0.lock().unwrap().iter() {
            if name.starts_with(prefix) {
                conv.state.lock().unwrap().accepting = true;
            }
        }
    }

    /// Recover the attachment result for a retried Desktop submission.
    pub(super) async fn submitted_attachments(
        &self,
        app: &App,
        name: &str,
        id: &str,
    ) -> Result<Option<Vec<PublicAttachment>>, BoxError> {
        if let Some(job) = self.conversation(name).find_turn(id) {
            return Ok(Some(
                job.attachments
                    .iter()
                    .map(|file| file.info.clone())
                    .collect(),
            ));
        }
        let Some(route) = app.topics.lookup_routed_message(name, id).await? else {
            return Ok(None);
        };
        let topic = app
            .topics
            .get(name, route.topic_id)
            .await?
            .ok_or("Routed topic is missing")?;
        let entries = app.agent.tape(topic.tape).entries().await?;
        let files = entries
            .iter()
            .rev()
            .find_map(|entry| match &entry.kind {
                EntryKind::Event { name, data }
                    if name == attachments::EVENT && data["message_id"] == id =>
                {
                    Some(attachments::public_items(data))
                }
                _ => None,
            })
            .unwrap_or_default();
        Ok(Some(files))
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
            caption,
            attachments,
            hint,
            external,
        } = submission;
        let tg_message_id = external.as_ref().map(|external| external.message_id);
        let trigger_seq = external.as_ref().map_or(0, |external| external.owner_seq);
        let arrival_reply_epoch = conv.reply_seq.load(SeqCst);

        let command = app.is_command(name, &caption, &attachments);
        let text = attachments::model_text(&caption, &attachments);
        if conv.find_turn(&id).is_some()
            || (!command && app.topics.lookup_routed_message(name, &id).await?.is_some())
        {
            // A retried send with an already recorded ID needs no second run.
            return Ok(());
        }
        let mut eyes = None;
        let topic = if command {
            Self::command_topic(app, name, hint).await?
        } else {
            if let Some(id) = tg_message_id {
                eyes = Some(delivery::Receipt::new(surface.clone(), id));
                let _ =
                    time::timeout(Duration::from_secs(1), surface.reaction(id, Some("👀"))).await;
            }
            let hint = if matches!(hint, RouteHint::Auto)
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
                .route_with_activity(name, &id, &text, hint, &conv.topic_activity())
                .await?;
            app.topics
                .get(name, decision.topic_id)
                .await?
                .ok_or("Routed topic is missing")?
        };
        if !command {
            app.approvals.flush_topic(name, &topic.tape).await;
        }
        Self::enqueue(
            app,
            name,
            &conv,
            Arc::new(QueuedTurn {
                id,
                text,
                caption,
                attachments,
                topic,
                tg_message_id,
                trigger_seq,
                arrival_reply_epoch,
                surface,
                command,
                internal_approval: None,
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
            .unwrap_or_else(|| default_topic(name)))
    }

    pub(super) async fn deliver_approval(
        &self,
        app: &Arc<App>,
        name: &str,
        thread_tape: &str,
        reply_to: Option<i64>,
        take_update: impl FnOnce() -> Option<ApprovalUpdate>,
    ) {
        let conv = self.0.lock().unwrap().get(name).cloned();
        let Some(conv) = conv else {
            tracing::debug!("Approval follow-up dropped because the conversation is unavailable");
            return;
        };
        let topic = async {
            if let Some(topic) = app.topics.find_by_tape(name, thread_tape).await? {
                return Ok::<_, BoxError>(topic);
            }
            Ok(app
                .topics
                .get(name, 1)
                .await?
                .unwrap_or_else(|| default_topic(name)))
        }
        .await;
        let Ok(topic) = topic else {
            tracing::debug!("Could not resolve the originating topic for an approval follow-up");
            return;
        };

        let mut state = conv.state.lock().unwrap();
        let Some(surface) = state.surface.clone().filter(|_| state.accepting) else {
            tracing::debug!("Approval follow-up dropped because the conversation is unavailable");
            return;
        };
        // Take the batch under the conversation lock so a concurrent stop can drop it.
        let Some(update) = take_update() else { return };
        let topic_id = topic.id;
        let slot = state.topics.entry(topic_id).or_default();
        let mut update =
            if let Some(running) = slot.running.as_ref().filter(|running| running.accepting) {
                match app.approvals.enqueue_turn(
                    app,
                    name,
                    &topic.tape,
                    &running.trigger.id,
                    reply_to,
                    update,
                ) {
                    Ok(()) => return,
                    Err(update) => update,
                }
            } else {
                update
            };
        update.add_pending_count(&app.approvals);
        let job = Arc::new(QueuedTurn {
            id: format!("approval-{}", update.id),
            text: update.text,
            caption: String::new(),
            attachments: Vec::new(),
            topic,
            tg_message_id: reply_to,
            trigger_seq: conv.owner_seq.load(SeqCst),
            arrival_reply_epoch: conv.reply_seq.load(SeqCst),
            surface: surface.clone(),
            command: false,
            internal_approval: Some(update.meta),
        });
        Self::enqueue_job(app, name, &conv, slot, job);
        surface.activity(&state, app);
        conv.changed.notify_waiters();
    }

    fn enqueue(app: &Arc<App>, name: &str, conv: &Arc<ConvState>, job: Arc<QueuedTurn>) {
        let topic_id = job.topic_id();
        let mut state = conv.state.lock().unwrap();
        let slot = state.topics.entry(topic_id).or_default();
        if job.is_owner_message()
            && slot.inbox.is_empty()
            && let Some(running) = slot.running.as_mut().filter(|running| running.accepting)
        {
            running.receive(job.clone());
        } else {
            Self::enqueue_job(app, name, conv, slot, job.clone());
        }
        job.surface.activity(&state, app);
        conv.changed.notify_waiters();
    }

    fn enqueue_job(
        app: &Arc<App>,
        name: &str,
        conv: &Arc<ConvState>,
        slot: &mut TopicSlot,
        job: Arc<QueuedTurn>,
    ) {
        let topic_id = job.topic_id();
        slot.inbox.push_back(job);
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

    async fn worker(app: Arc<App>, name: String, conv: Arc<ConvState>, topic_id: u64) {
        while let Some(job) = conv.front(topic_id) {
            let permit = if let Some(permits) = &conv.permits {
                Some(tokio::select! {
                    biased;
                    () = conv.front_changed(topic_id, &job) => continue,
                    permit = permits.clone().acquire_owned() => permit.expect("conversation semaphore stays open"),
                })
            } else {
                None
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
            let (work, active, registered) = {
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
                    progress: Mutex::default(),
                });
                let work = tokio::spawn({
                    let app = app.clone();
                    let stream = stream.clone();
                    let active = active.clone();
                    async move {
                        started.await?;
                        active.execute(&app, turn, &stream).await
                    }
                });
                let mut running = RunningTurn {
                    trigger: job.clone(),
                    title: display_topic.title.clone(),
                    pending: VecDeque::new(),
                    absorbed: Vec::new(),
                    max_absorbed_seq: job.trigger_seq,
                    reply_epoch: job.arrival_reply_epoch,
                    abort_handle: work.abort_handle(),
                    cancel_notify: cancelled,
                    accepting: !job.command,
                    cancelled: false,
                };
                job.surface.started(&job);
                while running.accepting
                    && slot
                        .inbox
                        .front()
                        .is_some_and(|message| message.is_owner_message())
                {
                    running.receive(slot.inbox.pop_front().expect("queued message"));
                }
                slot.running = Some(running);
                let registered =
                    app.register_turn(active.tape.name(), &name, &job.id, active.clone());
                job.surface.activity(&state, &app);
                let _ = start.send(());
                (work, active, registered)
            };

            let mut outcome = match work.await {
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
                if running.cancelled {
                    outcome = None;
                }
                if outcome.is_some() {
                    for message in running.pending.into_iter().rev() {
                        slot.inbox.push_front(message);
                    }
                } else {
                    cleanup.extend(running.pending);
                }
                cleanup
            };
            conv.changed.notify_waiters();

            active.finish_progress(outcome.as_ref());
            job.surface.finished(&job, outcome.as_ref(), &stream);
            registered.finish(outcome.is_some());
            drop(permit);
            if display_topic.created_at != 0
                && let Err(error) = app.topics.touch(&name, topic_id).await
            {
                tracing::warn!(%error, "Could not record topic activity");
            }
            if job.is_owner_message()
                && let Some(Ok(text)) = outcome
                && !text.trim().is_empty()
                && !display_topic.has_generated_title
            {
                Self::schedule_title(&app, &name, &conv, &job, text);
            }

            job.surface.activity(&conv.state.lock().unwrap(), &app);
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
            if let Err(error) = result {
                tracing::debug!(%error, "Topic title generation failed");
            }
            if let Some(slot) = conv.state.lock().unwrap().topics.get_mut(&topic_id) {
                slot.generating_title = false;
            }
        });
    }

    /// Snapshot active conversation work by conversation and topic ID from memory.
    pub(super) fn active_work(&self) -> Vec<ActiveConversationWork> {
        let conversations: Vec<_> = self
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(name, conv)| (name.clone(), conv.clone()))
            .collect();
        let mut work = Vec::new();
        for (conversation, conv) in conversations {
            let state = conv.state.lock().unwrap();
            for (&topic_id, slot) in &state.topics {
                let (status, job, title, request) = if let Some(running) = slot
                    .running
                    .as_ref()
                    .filter(|run| !run.cancelled && !run.trigger.command)
                {
                    (
                        "running",
                        &running.trigger,
                        &running.title,
                        running.owner_request(),
                    )
                } else if let Some(job) = slot.inbox.iter().find(|job| !job.command) {
                    ("queued", job, &job.topic.title, job.owner_request())
                } else {
                    continue;
                };
                work.push(ActiveConversationWork {
                    conversation: conversation.clone(),
                    topic_id,
                    tape: job.topic.tape.clone(),
                    title: title.clone(),
                    status,
                    request: request.unwrap_or_default().to_owned(),
                });
            }
        }
        work.sort_unstable_by(|a, b| {
            (&a.conversation, a.topic_id).cmp(&(&b.conversation, b.topic_id))
        });
        work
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

    pub(super) fn activity(&self, app: &App, name: &str) -> Value {
        let conv = self.conversation(name);
        activity(&conv.state.lock().unwrap(), app)
    }

    pub(super) async fn stop(&self, app: &App, name: &str, target: StopTarget) -> Vec<String> {
        let conv = self.conversation(name);
        let _intake = conv.route_lock.lock().await;
        let thread = if let StopTarget::Topic(id) = &target {
            app.topics
                .get(name, *id)
                .await
                .ok()
                .flatten()
                .map(|topic| topic.tape)
        } else {
            None
        };
        let cancelled = conv.cancel(app, name, target, thread.as_deref());
        let ids = cancelled.ids.clone();
        Self::finish_cancelled(app, &conv, cancelled).await;
        ids
    }

    async fn finish_cancelled(app: &App, conv: &ConvState, mut cancelled: Cancelled) {
        for job in &cancelled.queued {
            job.surface
                .finished(job, None, &delivery::Stream::default());
            job.surface.activity(&conv.state.lock().unwrap(), app);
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

    pub(super) async fn cancel_conversation(&self, app: &App, name: &str) {
        let conv = self.conversation(name);
        conv.disconnect(app, name);
        self.stop(app, name, StopTarget::All).await;
    }

    pub(super) async fn wait_idle(&self, name: &str) {
        self.conversation(name).wait_idle().await;
    }

    pub(super) fn disconnect_prefix(&self, app: &App, prefix: &str) {
        for (name, conv) in self.0.lock().unwrap().iter() {
            if name.starts_with(prefix) {
                conv.disconnect(app, name);
            }
        }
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
        for (name, conv) in &conversations {
            conv.disconnect(app, name);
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
                let cancelled = conv.cancel(app, &name, StopTarget::All, None);
                let app = app.clone();
                cleanups.spawn(async move {
                    Self::finish_cancelled(&app, &conv, cancelled).await;
                });
            }
            while cleanups.join_next().await.is_some() {}
        }
    }
}

fn default_topic(name: &str) -> TopicInfo {
    TopicInfo {
        id: 1,
        tape: name.to_owned(),
        title: String::new(),
        has_generated_title: false,
        created_at: 0,
        last_at: 0,
        dormant: false,
    }
}

fn activity(state: &State, app: &App) -> Value {
    let (sleeping, tasks_running) = app.live.activity();
    let mut turns: Vec<_> = state
        .topics
        .values()
        .filter_map(|slot| Some(&slot.running.as_ref()?.trigger.id))
        .collect();
    turns.sort_unstable();
    let queued = state
        .topics
        .values()
        .map(|slot| slot.inbox.len())
        .sum::<usize>();
    json!({"busy": !turns.is_empty(), "queued": queued, "sleeping": sleeping,
        "tasks_running": tasks_running, "turns": turns})
}

impl ConvState {
    fn new(name: &str) -> Self {
        Self {
            route_lock: AsyncMutex::new(()),
            permits: (name == CLI_TAPE).then(|| Arc::new(Semaphore::new(CLI_CONCURRENCY))),
            state: Mutex::new(State {
                surface: None,
                topics: HashMap::new(),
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

    fn find_turn(&self, id: &str) -> Option<Arc<QueuedTurn>> {
        self.state.lock().unwrap().topics.values().find_map(|slot| {
            slot.inbox
                .iter()
                .find(|job| job.id == id)
                .or_else(|| {
                    let turn = slot.running.as_ref()?;
                    std::iter::once(&turn.trigger)
                        .chain(&turn.pending)
                        .chain(&turn.absorbed)
                        .find(|job| job.id == id)
                })
                .cloned()
        })
    }

    fn topic_activity(&self) -> HashMap<u64, TopicActivity> {
        self.state
            .lock()
            .unwrap()
            .topics
            .iter()
            .filter_map(|(&topic, slot)| {
                let activity =
                    if let Some(turn) = slot.running.as_ref().filter(|turn| turn.accepting) {
                        TopicActivity::Running {
                            prompt: if turn.trigger.is_owner_message() {
                                turn.trigger.text.clone()
                            } else {
                                String::new()
                            },
                            pending: turn.pending.iter().map(|job| job.text.clone()).collect(),
                        }
                    } else {
                        let prompts: Vec<_> = slot
                            .inbox
                            .iter()
                            .filter(|job| job.is_owner_message())
                            .map(|job| job.text.clone())
                            .collect();
                        if prompts.is_empty() {
                            return None;
                        }
                        TopicActivity::Queued { prompts }
                    };
                Some((topic, activity))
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

    fn disconnect(&self, app: &App, name: &str) {
        let mut state = self.state.lock().unwrap();
        state.accepting = false;
        state.surface = None;
        app.approvals.cancel_conversation(name);
    }

    fn cancel(&self, app: &App, name: &str, target: StopTarget, thread: Option<&str>) -> Cancelled {
        let mut state = self.state.lock().unwrap();
        match &target {
            StopTarget::All => app.approvals.discard_batches(name, None),
            StopTarget::Turn(turn) => app.approvals.cancel_turn(name, turn),
            StopTarget::Topic(_) if thread.is_some() => app.approvals.discard_batches(name, thread),
            StopTarget::Topic(_) => (),
        }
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
                running.cancelled = true;
                app.approvals.cancel_turn(name, &running.trigger.id);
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
}

fn is_front(slot: &TopicSlot, job: &Arc<QueuedTurn>) -> bool {
    slot.inbox
        .front()
        .is_some_and(|front| Arc::ptr_eq(front, job))
}

#[derive(Default)]
struct Cancelled {
    ids: Vec<String>,
    queued: Vec<Arc<QueuedTurn>>,
    running: Vec<watch::Receiver<()>>,
}

async fn clear_reactions(jobs: &[Arc<QueuedTurn>]) {
    let mut reactions = JoinSet::new();
    for job in jobs {
        if job.is_owner_message()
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
