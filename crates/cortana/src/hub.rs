//! Per-conversation and shared-owner routing, turn scheduling, and cancellation.

mod delivery;
mod persistence;
#[cfg(test)]
#[path = "hub_tests.rs"]
mod tests;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use cortana_channel_telegram::Quoted;
use cortana_core::{BoxError, EntryKind};
use cortana_topic::{
    ClarificationCandidate, ClarificationResolution, ExternalMatch, PendingClarification,
    RouteHint, RouteOutcome, RouteRequest, TopicActivity, TopicInfo, TopicWork,
};
use serde_json::{Map, Value, json};
use tokio::{
    sync::{Mutex as AsyncMutex, Notify, Semaphore, oneshot, watch},
    task::{AbortHandle, JoinHandle, JoinSet},
    time,
};

use crate::{
    CLI_TAPE,
    app::App,
    approvals::ApprovalUpdate,
    attachments::{self, Attachment, PublicAttachment},
    channels::chat_id,
    desktop::DESKTOP_TAPE,
    owner_scope::{OWNER_SPACE, RoutingScope, TapeTopic},
    reply_context::ReplyTo,
};

pub(super) use delivery::{Surface, task_reply_id};
use persistence::ShutdownWork;

pub(super) const TURN_STATE_KEY: &str = "cortana.turn";
pub(super) use cortana_store_sqlite::MOVE_IGNORE_FRAME;
pub(super) const CLI_CONCURRENCY: usize = 1;
pub(crate) const DESKTOP_CLARIFICATION_OWNER_EVENT: &str = "desktop_clarification_owner";
pub(crate) const DESKTOP_CLARIFICATION_REPLY_EVENT: &str = "desktop_clarification_reply";
const CLEANUP_GRACE: Duration = Duration::from_millis(750);
const CLARIFICATION_TTL_MS: u64 = 15 * 60 * 1000;
const CLARIFICATION_CANCEL_REPLY: &str = "好的，已取消刚才的操作。";

#[derive(Clone, Default)]
pub(super) struct Hub(Arc<HubInner>);

#[derive(Default)]
struct HubInner {
    channels: Mutex<HashMap<String, Arc<ConvState>>>,
    spaces: Mutex<HashMap<String, Arc<SpaceState>>>,
}

/// A conversation topic with a running or queued turn in this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActiveConversationWork {
    /// Physical channel currently handling the topic.
    pub conversation: String,
    /// Topic ID within its routing space.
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
    permits: Option<Arc<Semaphore>>,
    state: Mutex<ChannelState>,
    accepting_flag: AtomicBool,
    revoked_flag: AtomicBool,
    preserving: AtomicBool,
    disconnect_tx: watch::Sender<u64>,
    owner_seq: AtomicU64,
    reply_seq: AtomicU64,
    // Serialize Telegram sends so the reply clock reflects delivery order.
    reply_lock: AsyncMutex<ReplyClock>,
}

struct ChannelState {
    surface: Option<Surface>,
    accepting: bool,
}

#[derive(Default)]
pub(super) struct SpaceState {
    route_lock: AsyncMutex<()>,
    // Leaf async lock (strictly below `route_lock`) serializing clarification writes & clears
    // without blocking cancellation on long-running LLM routing calls.
    clarification_lock: AsyncMutex<()>,
    topics: Mutex<HashMap<u64, TopicSlot>>,
    changed: Notify,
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
    finishing: Option<(String, watch::Receiver<()>)>,
    generating_title: Option<JoinHandle<()>>,
}

struct RunningTurn {
    trigger: Arc<QueuedTurn>,
    start_entry_id: u64,
    active_channel: String,
    active_turn_id: String,
    active_surface: Surface,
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
        if self.active_channel == job.channel
            && matches!(job.surface, Surface::Desktop(_))
            && self.pending.iter().all(|queued| {
                queued.channel == self.active_channel && queued.interjected_emitted.load(SeqCst)
            })
        {
            job.surface.interjected(&self.active_turn_id, &job);
            job.interjected_emitted.store(true, SeqCst);
        }
        self.pending.push_back(job);
    }

    fn involves_channel(&self, channel: &str) -> bool {
        self.active_channel == channel
            || self.trigger.channel == channel
            || self.pending.iter().any(|job| job.channel == channel)
            || self.absorbed.iter().any(|job| job.channel == channel)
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
    pub surface: Option<Surface>,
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
    channel: String,
    conv: Arc<ConvState>,
    text: String,
    caption: String,
    display_text: Option<String>,
    display_attachments: Option<Vec<PublicAttachment>>,
    attachments: Vec<Attachment>,
    topic: TopicInfo,
    tg_message_id: Option<i64>,
    original_tg_message_id: Option<i64>,
    reply_to: Option<ReplyTo>,
    trigger_seq: u64,
    arrival_reply_epoch: u64,
    surface: Surface,
    command: bool,
    internal_approval: Option<Map<String, Value>>,
    resume_mode: Option<ResumeMode>,
    interjected_emitted: AtomicBool,
}

#[derive(Clone, Copy)]
enum ResumeMode {
    Continue { interrupted_tool: bool },
    Queued,
}

impl QueuedTurn {
    fn topic_id(&self) -> u64 {
        self.topic.id
    }

    fn is_owner_message(&self) -> bool {
        !self.command && self.internal_approval.is_none()
    }

    fn can_interject(&self) -> bool {
        self.is_owner_message() && self.resume_mode.is_none() && !self.conv.preserving.load(SeqCst)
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

struct ClarificationRouted {
    topic: TopicInfo,
    text: String,
    caption: String,
    display_text: Option<String>,
    display_attachments: Option<Vec<PublicAttachment>>,
    attachments: Vec<Attachment>,
    reply_to: Option<ReplyTo>,
}

enum ScopeAuth {
    Allowed(Surface),
    DemotedToIsolated,
    Revoked,
}

enum ClarificationAction {
    Handled,
    Routed(Box<ClarificationRouted>),
    Unrelated,
    AuthChanged(ScopeAuth),
}

enum OpenClarificationOutcome {
    Opened,
    Dropped,
    AuthChanged(ScopeAuth),
}

pub(super) fn is_turn_authorized_sync(
    app: &App,
    space: &str,
    channel: &str,
    surface: &Surface,
    conv: &ConvState,
) -> bool {
    if conv.is_revoked() || !conv.is_accepting() {
        return false;
    }
    if !channel.starts_with("telegram:") {
        return true;
    }
    if let Surface::Telegram(telegram) = surface
        && !telegram.chat.is_authorized()
    {
        return false;
    }
    if space == OWNER_SPACE {
        return chat_id(channel).is_some_and(|uid| app.owner_scope.can_share_telegram_sync(uid));
    }
    true
}

pub(super) fn is_active_output_authorized_sync(
    owner_scope: &crate::owner_scope::OwnerScope,
    space: &str,
    channel: &str,
    surface: &Surface,
    conv: &ConvState,
) -> bool {
    if !channel.starts_with("telegram:") {
        return true;
    }
    if conv.is_revoked() {
        return false;
    }
    if let Surface::Telegram(telegram) = surface
        && !telegram.chat.is_authorized()
    {
        return false;
    }
    if space == OWNER_SPACE {
        return chat_id(channel).is_some_and(|uid| owner_scope.can_share_telegram_sync(uid));
    }
    true
}

fn is_clarification_asker_authorized(
    app: &App,
    space: &str,
    pending: &PendingClarification,
) -> bool {
    if space != OWNER_SPACE || !pending.asked_channel.starts_with("telegram:") {
        return true;
    }
    chat_id(&pending.asked_channel).is_some_and(|uid| {
        app.owner_scope.can_share_telegram_sync(uid)
            && !app.hub.is_channel_revoked(&pending.asked_channel)
    })
}

fn check_scope_auth(
    app: &App,
    scope: &RoutingScope,
    conv: &ConvState,
    explicit_surface: Option<&Surface>,
) -> Result<ScopeAuth, BoxError> {
    if !scope.channel.starts_with("telegram:") {
        return conv.surface().map(ScopeAuth::Allowed);
    }
    if !conv.is_accepting() {
        return Ok(ScopeAuth::Revoked);
    }
    let surface = match explicit_surface {
        Some(surface) => surface.clone(),
        None => match conv.surface() {
            Ok(surface) => surface,
            Err(_) => return Ok(ScopeAuth::Revoked),
        },
    };
    if let Surface::Telegram(telegram) = &surface
        && (!telegram.chat.is_authorized() || !telegram.chat.is_sending())
    {
        return Ok(ScopeAuth::Revoked);
    }
    if scope.space == OWNER_SPACE
        && !chat_id(&scope.channel).is_some_and(|uid| app.owner_scope.can_share_telegram_sync(uid))
    {
        return Ok(ScopeAuth::DemotedToIsolated);
    }
    Ok(ScopeAuth::Allowed(surface))
}

async fn wait_opt_watch<T>(
    rx: &mut Option<watch::Receiver<T>>,
) -> Result<(), watch::error::RecvError> {
    match rx {
        Some(rx) => rx.changed().await,
        None => std::future::pending().await,
    }
}

async fn wait_scope_invalidated(
    app: &App,
    scope: &RoutingScope,
    conv: &ConvState,
    chat: Option<&cortana_channel_telegram::Chat>,
) {
    if !scope.channel.starts_with("telegram:") {
        std::future::pending::<()>().await;
        return;
    }
    let mut policy_rx = app.owner_scope.subscribe_policy();
    let mut disconnect_rx = conv.subscribe_disconnect();
    let mut allowlist_rx = chat.map(cortana_channel_telegram::Chat::subscribe_allowlist);
    let mut sending_rx = chat.map(cortana_channel_telegram::Chat::subscribe_sending);
    loop {
        if !conv.is_accepting()
            || chat.is_some_and(|chat| !chat.is_authorized() || !chat.is_sending())
            || (scope.space == OWNER_SPACE
                && !chat_id(&scope.channel)
                    .is_some_and(|uid| app.owner_scope.can_share_telegram_sync(uid)))
        {
            return;
        }
        tokio::select! {
            res = policy_rx.changed() => {
                if res.is_err() {
                    return;
                }
            }
            res = disconnect_rx.changed() => {
                if res.is_err() {
                    return;
                }
            }
            res = wait_opt_watch(&mut allowlist_rx) => {
                if res.is_err() {
                    return;
                }
            }
            res = wait_opt_watch(&mut sending_rx) => {
                if res.is_err() {
                    return;
                }
            }
        }
    }
}

impl Hub {
    pub(super) fn conversation(&self, name: &str) -> Arc<ConvState> {
        self.0
            .channels
            .lock()
            .unwrap()
            .entry(name.to_owned())
            .or_insert_with(|| Arc::new(ConvState::new(name)))
            .clone()
    }

    pub(super) fn space(&self, space: &str) -> Arc<SpaceState> {
        self.0
            .spaces
            .lock()
            .unwrap()
            .entry(space.to_owned())
            .or_default()
            .clone()
    }

    pub(super) fn attach(&self, name: &str, surface: Surface) {
        let surface = match surface {
            Surface::Telegram(telegram) => {
                if !telegram.chat.is_authorized() {
                    return;
                }
                if telegram.private {
                    Surface::Telegram(telegram)
                } else {
                    Surface::telegram(telegram.chat.without_sender(), false)
                }
            }
            other => other,
        };
        let conv = self.conversation(name);
        let mut state = conv.state.lock().unwrap();
        if conv.preserving.load(SeqCst) {
            return;
        }
        state.surface = Some(surface);
        state.accepting = true;
        conv.accepting_flag.store(true, SeqCst);
        conv.revoked_flag.store(false, SeqCst);
    }

    pub(super) fn with_approval_surface<T>(
        &self,
        name: &str,
        fallback: Surface,
        reserve: impl FnOnce() -> T,
    ) -> Option<T> {
        let conv = self.conversation(name);
        let mut state = conv.state.lock().unwrap();
        if !state.accepting || conv.is_revoked() {
            return None;
        }
        let effective = state.surface.as_ref().unwrap_or(&fallback);
        if let Surface::Telegram(telegram) = effective
            && (!telegram.chat.is_authorized() || !telegram.chat.is_sending())
        {
            return None;
        }
        // A recovered Telegram task can open a card before the first inbound message.
        state.surface.get_or_insert(fallback);
        Some(reserve())
    }

    /// Return `true` if `channel` has been explicitly revoked or its attached Telegram
    /// surface is no longer permitted by the live allowlist.
    pub(super) fn is_channel_revoked(&self, channel: &str) -> bool {
        let conv = self.0.channels.lock().unwrap().get(channel).cloned();
        let Some(conv) = conv else {
            return false;
        };
        if conv.is_revoked() {
            return true;
        }
        let state = conv.state.lock().unwrap();
        matches!(
            &state.surface,
            Some(Surface::Telegram(telegram))
                if !telegram.chat.is_authorized() || !telegram.chat.is_sending()
        )
    }

    pub(super) fn resume_prefix(&self, prefix: &str) {
        for (name, conv) in self.0.channels.lock().unwrap().iter() {
            if name.starts_with(prefix) {
                conv.state.lock().unwrap().accepting = true;
                conv.preserving.store(false, SeqCst);
                conv.accepting_flag.store(true, SeqCst);
                conv.revoked_flag.store(false, SeqCst);
            }
        }
    }

    pub(super) fn resume_conversation(&self, channel: &str) {
        if let Some(conv) = self.0.channels.lock().unwrap().get(channel).cloned() {
            conv.state.lock().unwrap().accepting = true;
            conv.preserving.store(false, SeqCst);
            conv.accepting_flag.store(true, SeqCst);
            conv.revoked_flag.store(false, SeqCst);
        }
    }

    pub(super) fn notify_desktop_activity(&self, app: &App) {
        let surface = self
            .0
            .channels
            .lock()
            .unwrap()
            .get(DESKTOP_TAPE)
            .and_then(|conv| conv.state.lock().unwrap().surface.clone());
        if let Some(Surface::Desktop(desktop)) = surface {
            let mut event = self.activity(app, DESKTOP_TAPE);
            event["event"] = json!("activity");
            let _ = desktop.emit(event);
        }
    }

    /// Recover the attachment result for a retried Desktop submission.
    pub(super) async fn submitted_attachments(
        &self,
        app: &App,
        channel: &str,
        id: &str,
    ) -> Result<Option<Vec<PublicAttachment>>, BoxError> {
        for space in candidate_spaces(channel) {
            if let Some(job) = self.find_turn_in_space(&space, channel, id) {
                if let Some(display) = &job.display_attachments {
                    return Ok(Some(display.clone()));
                }
                return Ok(Some(
                    job.attachments
                        .iter()
                        .map(|file| file.info.clone())
                        .collect(),
                ));
            }
        }
        let space = app
            .owner_scope
            .lookup_space_readonly(&app.topics, app.store.as_ref(), channel)
            .await?;
        if let Some(pending) = app.topics.pending_clarification(&space).await?
            && pending.asked_channel == channel
            && pending.original_message_id == id
        {
            let files: Vec<PublicAttachment> = pending
                .original_attachments
                .iter()
                .filter_map(|value| serde_json::from_value::<Attachment>(value.clone()).ok())
                .map(|file| file.info)
                .collect();
            return Ok(Some(files));
        }
        let Some(route) = app
            .topics
            .lookup_routed_message_in(&space, channel, id)
            .await?
        else {
            if app
                .topics
                .is_message_handled_in(&space, channel, id)
                .await?
            {
                let entries = app.agent.tape(format!("{space}~topics")).entries().await?;
                let files = entries
                    .iter()
                    .rev()
                    .find_map(|entry| match &entry.kind {
                        EntryKind::Event { name, data }
                            if name == DESKTOP_CLARIFICATION_OWNER_EVENT
                                && data["message_id"] == id =>
                        {
                            Some(
                                data["attachments"]
                                    .as_array()
                                    .map(|items| {
                                        items
                                            .iter()
                                            .filter_map(|item| {
                                                serde_json::from_value::<PublicAttachment>(
                                                    item.clone(),
                                                )
                                                .ok()
                                            })
                                            .collect::<Vec<_>>()
                                    })
                                    .unwrap_or_default(),
                            )
                        }
                        _ => None,
                    })
                    .unwrap_or_default();
                return Ok(Some(files));
            }
            return Ok(None);
        };
        let topic = app
            .topics
            .get(&space, route.topic_id)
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
        channel: &str,
        submission: Submission,
    ) -> Result<(), BoxError> {
        let scope = app
            .owner_scope
            .resolve_channel(&app.topics, app.store.as_ref(), channel)
            .await?;
        self.submit_in_scope(app, scope, submission).await
    }

    pub(super) async fn submit_in_scope(
        &self,
        app: &Arc<App>,
        mut scope: RoutingScope,
        submission: Submission,
    ) -> Result<(), BoxError> {
        let Submission {
            id,
            caption,
            attachments,
            hint,
            external,
        } = submission;
        let tg_message_id = external.as_ref().map(|external| external.message_id);
        let trigger_seq = external.as_ref().map_or(0, |external| external.owner_seq);
        let quoted = external
            .as_ref()
            .and_then(|external| external.quoted.clone());
        let explicit_surface = external.and_then(|external| external.surface);
        let explicit_chat = match &explicit_surface {
            Some(Surface::Telegram(telegram)) => Some(telegram.chat.clone()),
            _ => None,
        };
        let mut attempts = 0usize;

        loop {
            attempts += 1;
            let conv = self.conversation(&scope.channel);
            let space_state = self.space(&scope.space);

            // While waiting for `OWNER_SPACE`'s `route_lock`, react immediately if Telegram is
            // demoted or revoked instead of stalling behind Desktop's routing judge.
            let intake = if scope.channel.starts_with("telegram:") {
                tokio::select! {
                    biased;
                    () = wait_scope_invalidated(app, &scope, &conv, explicit_chat.as_ref()) => {
                        match check_scope_auth(app, &scope, &conv, explicit_surface.as_ref())? {
                            ScopeAuth::Revoked => return Ok(()),
                            ScopeAuth::DemotedToIsolated if attempts < 2 => {
                                scope = app
                                    .owner_scope
                                    .resolve_isolated_telegram(&app.topics, &scope.channel)
                                    .await?;
                                continue;
                            }
                            ScopeAuth::DemotedToIsolated => return Ok(()),
                            ScopeAuth::Allowed(_) => space_state.route_lock.lock().await,
                        }
                    }
                    guard = space_state.route_lock.lock() => guard,
                }
            } else {
                space_state.route_lock.lock().await
            };

            let surface = match check_scope_auth(app, &scope, &conv, explicit_surface.as_ref())? {
                ScopeAuth::Allowed(surface) => surface,
                ScopeAuth::Revoked => return Ok(()),
                ScopeAuth::DemotedToIsolated if attempts < 2 => {
                    drop(intake);
                    scope = app
                        .owner_scope
                        .resolve_isolated_telegram(&app.topics, &scope.channel)
                        .await?;
                    continue;
                }
                ScopeAuth::DemotedToIsolated => return Ok(()),
            };
            let tg_chat = match &surface {
                Surface::Telegram(telegram) => Some(telegram.chat.clone()),
                _ => explicit_chat.clone(),
            };
            let arrival_reply_epoch = conv.reply_seq.load(SeqCst);

            let command = app.is_command(&scope.channel, &caption, &attachments);
            let text = attachments::model_text(&caption, &attachments);
            if space_state.find_turn(&scope.channel, &id).is_some()
                || (!command
                    && app
                        .topics
                        .is_message_handled_in(&scope.space, &scope.channel, &id)
                        .await?)
            {
                // A retried send with an already recorded ID needs no second run.
                return Ok(());
            }
            let mut eyes = None;
            if !command && let Some(msg_id) = tg_message_id {
                eyes = Some(delivery::Receipt::new(surface.clone(), msg_id));
                let _ = time::timeout(Duration::from_secs(1), surface.reaction(msg_id, Some("👀")))
                    .await;
            }

            // Resolve any Telegram quoted message against the active routing space.
            let mut reply_to = quoted
                .as_ref()
                .map(|quote| ReplyTo::new(&scope.channel, quote));
            let mut original_tg_message_id = None;
            let mut quoted_clarification_id: Option<String> = None;
            let resolved_hint = if !command
                && matches!(hint, RouteHint::Auto)
                && let Some(quoted) = quoted.as_ref()
            {
                match app
                    .topics
                    .lookup_external_message_in(&scope.space, &scope.channel, quoted.message_id)
                    .await?
                {
                    Some(ExternalMatch::Clarification(clar_id)) => {
                        quoted_clarification_id = Some(clar_id);
                        RouteHint::Auto
                    }
                    Some(ExternalMatch::Topic(topic_id)) => {
                        let is_dormant =
                            if let Some(topic) = app.topics.get(&scope.space, topic_id).await? {
                                if topic.dormant {
                                    let work = build_topic_work(
                                        app,
                                        &space_state,
                                        std::slice::from_ref(&topic),
                                    );
                                    !work.get(&topic_id).is_some_and(TopicWork::is_active)
                                } else {
                                    false
                                }
                            } else {
                                false
                            };
                        if is_dormant {
                            RouteHint::QuotedDormant {
                                topic_id,
                                text: quoted.text.clone(),
                            }
                        } else {
                            RouteHint::Topic(topic_id)
                        }
                    }
                    None => RouteHint::Quoted {
                        text: quoted.text.clone(),
                    },
                }
            } else {
                hint.clone()
            };

            match check_scope_auth(app, &scope, &conv, Some(&surface))? {
                ScopeAuth::Allowed(_) => (),
                ScopeAuth::Revoked => return Ok(()),
                ScopeAuth::DemotedToIsolated if attempts < 2 => {
                    drop(intake);
                    scope = app
                        .owner_scope
                        .resolve_isolated_telegram(&app.topics, &scope.channel)
                        .await?;
                    continue;
                }
                ScopeAuth::DemotedToIsolated => return Ok(()),
            }

            // Check for an active persisted clarification before normal routing.
            let mut routed_override = None;
            if !command
                && let Some(pending) = app.topics.pending_clarification(&scope.space).await?
            {
                if pending.asked_channel == scope.channel && pending.original_message_id == id {
                    // Idempotent retry of the message that opened this clarification.
                    return Ok(());
                }
                let pending_stale = now_ms().saturating_sub(pending.created_at)
                    >= CLARIFICATION_TTL_MS
                    || !is_clarification_asker_authorized(app, &scope.space, &pending);
                if pending_stale {
                    let _clar = space_state.clarification_lock.lock().await;
                    if app
                        .topics
                        .clear_clarification(&scope.space, Some(&pending.id))
                        .await
                        .unwrap_or(false)
                    {
                        let _ = app
                            .topics
                            .record_dismissed_message(
                                &scope.space,
                                &pending.asked_channel,
                                &pending.original_message_id,
                                pending.created_at,
                            )
                            .await;
                    }
                } else if matches!(resolved_hint, RouteHint::Auto | RouteHint::Quoted { .. }) {
                    let quoted_clarification =
                        quoted_clarification_id.as_deref() == Some(pending.id.as_str());
                    match self
                        .handle_pending_clarification(
                            app,
                            &scope,
                            &conv,
                            &space_state,
                            &surface,
                            &pending,
                            &id,
                            &caption,
                            &text,
                            &attachments,
                            tg_message_id,
                            quoted_clarification,
                        )
                        .await?
                    {
                        ClarificationAction::Handled => return Ok(()),
                        ClarificationAction::AuthChanged(ScopeAuth::Revoked) => return Ok(()),
                        ClarificationAction::AuthChanged(ScopeAuth::DemotedToIsolated)
                            if attempts < 2 =>
                        {
                            drop(intake);
                            scope = app
                                .owner_scope
                                .resolve_isolated_telegram(&app.topics, &scope.channel)
                                .await?;
                            continue;
                        }
                        ClarificationAction::AuthChanged(_) => return Ok(()),
                        ClarificationAction::Routed(routed) => {
                            let ClarificationRouted {
                                topic,
                                text,
                                caption,
                                display_text,
                                display_attachments,
                                attachments,
                                reply_to: original_reply_to,
                            } = *routed;
                            reply_to =
                                original_reply_to.or(reply_to.filter(|_| !quoted_clarification));
                            if pending.asked_channel == scope.channel
                                && let Some(current_id) = tg_message_id
                            {
                                original_tg_message_id = pending
                                    .original_message_id
                                    .parse::<i64>()
                                    .ok()
                                    .filter(|&original_id| original_id != current_id);
                            }
                            routed_override = Some((
                                topic,
                                text,
                                caption,
                                display_text,
                                display_attachments,
                                attachments,
                            ));
                        }
                        ClarificationAction::Unrelated => (),
                    }
                } else {
                    // Explicit topic target (`RouteHint::Topic` / `QuotedDormant` / `New`) supersedes
                    // any stale clarification so later messages are never hijacked.
                    let _clar = space_state.clarification_lock.lock().await;
                    if app
                        .topics
                        .clear_clarification(&scope.space, Some(&pending.id))
                        .await
                        .unwrap_or(false)
                    {
                        let _ = app
                            .topics
                            .record_dismissed_message(
                                &scope.space,
                                &pending.asked_channel,
                                &pending.original_message_id,
                                pending.created_at,
                            )
                            .await;
                    }
                }
            }

            let (
                topic,
                final_text,
                final_caption,
                display_text,
                display_attachments,
                final_attachments,
            ) = if let Some(resolved) = routed_override {
                resolved
            } else if command {
                (
                    Self::command_topic(app, &scope.space, resolved_hint).await?,
                    text,
                    caption.clone(),
                    None,
                    None,
                    attachments.clone(),
                )
            } else {
                let topics = app.topics.list(&scope.space, true).await?;
                let work = build_topic_work(app, &space_state, &topics);
                let has_dormant = topics.iter().any(|topic| topic.dormant);
                let can_read_memory =
                    scope.channel == DESKTOP_TAPE || scope.channel == CLI_TAPE || scope.shared;
                let memory_excerpts = if has_dormant && can_read_memory {
                    app.memory.routing_excerpts().await.unwrap_or_default()
                } else {
                    Vec::new()
                };
                let route_fut = app.topics.route_in_space(
                    &scope.space,
                    RouteRequest {
                        channel: &scope.channel,
                        message_id: &id,
                        text: &text,
                        hint: resolved_hint,
                        activity: &work,
                        memory_excerpts: &memory_excerpts,
                        allow_ambiguous: scope.channel != CLI_TAPE,
                    },
                );
                let outcome = if scope.channel.starts_with("telegram:") {
                    tokio::select! {
                        biased;
                        () = wait_scope_invalidated(app, &scope, &conv, tg_chat.as_ref()) => {
                            match check_scope_auth(app, &scope, &conv, Some(&surface))? {
                                ScopeAuth::Revoked => return Ok(()),
                                ScopeAuth::DemotedToIsolated if attempts < 2 => {
                                    drop(intake);
                                    scope = app
                                        .owner_scope
                                        .resolve_isolated_telegram(&app.topics, &scope.channel)
                                        .await?;
                                    continue;
                                }
                                ScopeAuth::DemotedToIsolated => return Ok(()),
                                ScopeAuth::Allowed(_) => return Ok(()),
                            }
                        }
                        res = route_fut => res?,
                    }
                } else {
                    route_fut.await?
                };
                match check_scope_auth(app, &scope, &conv, Some(&surface))? {
                    ScopeAuth::Allowed(_) => (),
                    ScopeAuth::Revoked => return Ok(()),
                    ScopeAuth::DemotedToIsolated if attempts < 2 => {
                        drop(intake);
                        scope = app
                            .owner_scope
                            .resolve_isolated_telegram(&app.topics, &scope.channel)
                            .await?;
                        continue;
                    }
                    ScopeAuth::DemotedToIsolated => return Ok(()),
                }
                match outcome {
                    RouteOutcome::Selected(decision) => {
                        let topic = app
                            .topics
                            .get(&scope.space, decision.topic_id)
                            .await?
                            .ok_or("Routed topic is missing")?;
                        (
                            topic,
                            text,
                            caption.clone(),
                            None,
                            None,
                            attachments.clone(),
                        )
                    }
                    RouteOutcome::Ambiguous { candidates } => {
                        match self
                            .open_clarification(
                                app,
                                &scope,
                                &conv,
                                &space_state,
                                &surface,
                                &id,
                                &caption,
                                &attachments,
                                tg_message_id,
                                reply_to.as_ref(),
                                candidates,
                            )
                            .await?
                        {
                            OpenClarificationOutcome::Opened
                            | OpenClarificationOutcome::Dropped => return Ok(()),
                            OpenClarificationOutcome::AuthChanged(ScopeAuth::Revoked) => {
                                return Ok(());
                            }
                            OpenClarificationOutcome::AuthChanged(ScopeAuth::DemotedToIsolated)
                                if attempts < 2 =>
                            {
                                drop(intake);
                                scope = app
                                    .owner_scope
                                    .resolve_isolated_telegram(&app.topics, &scope.channel)
                                    .await?;
                                continue;
                            }
                            OpenClarificationOutcome::AuthChanged(_) => return Ok(()),
                        }
                    }
                }
            };

            match check_scope_auth(app, &scope, &conv, Some(&surface))? {
                ScopeAuth::Allowed(_) => (),
                ScopeAuth::Revoked => return Ok(()),
                ScopeAuth::DemotedToIsolated if attempts < 2 => {
                    drop(intake);
                    scope = app
                        .owner_scope
                        .resolve_isolated_telegram(&app.topics, &scope.channel)
                        .await?;
                    continue;
                }
                ScopeAuth::DemotedToIsolated => return Ok(()),
            }

            if !command {
                app.approvals
                    .flush_topic(&scope.channel, &topic.tape, scope.space == OWNER_SPACE)
                    .await;
            }
            let queued = self.enqueue(
                app,
                &scope.space,
                &space_state,
                Arc::new(QueuedTurn {
                    id: id.clone(),
                    channel: scope.channel.clone(),
                    conv: conv.clone(),
                    text: final_text,
                    caption: final_caption,
                    display_text,
                    display_attachments,
                    attachments: final_attachments,
                    topic,
                    tg_message_id,
                    original_tg_message_id,
                    reply_to,
                    trigger_seq,
                    arrival_reply_epoch,
                    surface: surface.clone(),
                    command,
                    internal_approval: None,
                    resume_mode: None,
                    interjected_emitted: AtomicBool::new(false),
                }),
            );
            if !queued {
                match check_scope_auth(app, &scope, &conv, Some(&surface))? {
                    ScopeAuth::DemotedToIsolated if attempts < 2 => {
                        drop(intake);
                        scope = app
                            .owner_scope
                            .resolve_isolated_telegram(&app.topics, &scope.channel)
                            .await?;
                        continue;
                    }
                    _ => return Ok(()),
                }
            }
            if let Some(eyes) = &mut eyes {
                eyes.handoff_to_worker();
            }
            return Ok(());
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_clarification(
        &self,
        app: &App,
        scope: &RoutingScope,
        conv: &ConvState,
        space_state: &SpaceState,
        surface: &Surface,
        id: &str,
        caption: &str,
        attachments: &[Attachment],
        tg_message_id: Option<i64>,
        reply_to: Option<&ReplyTo>,
        candidates: Vec<ClarificationCandidate>,
    ) -> Result<OpenClarificationOutcome, BoxError> {
        let prompt_text = format_clarification_prompt(&candidates);
        let clar_id = format!("clar-{}-{}", now_ms(), id);
        let original_attachments: Vec<Value> = attachments
            .iter()
            .filter_map(|item| serde_json::to_value(item).ok())
            .collect();
        let pending = PendingClarification {
            id: clar_id.clone(),
            asked_channel: scope.channel.clone(),
            original_message_id: id.to_owned(),
            original_text: caption.to_owned(),
            original_attachments,
            original_reply_to: reply_to.map(|reply| json!(reply)),
            candidates,
            prompt_text: prompt_text.clone(),
            created_at: now_ms(),
        };
        if let Surface::Desktop(desktop) = surface {
            let _ = desktop.emit(json!({"event": "turn_started", "turn": id}));
            let public_files: Vec<PublicAttachment> =
                attachments.iter().map(|item| item.info.clone()).collect();
            let ledger_tape = app.agent.tape(format!("{}~topics", scope.space));
            ledger_tape
                .event(
                    DESKTOP_CLARIFICATION_OWNER_EVENT,
                    json!({
                        "message_id": id,
                        "text": caption,
                        "attachments": public_files,
                    }),
                )
                .await?;
            {
                let _clar = space_state.clarification_lock.lock().await;
                app.topics.set_clarification(&scope.space, pending).await?;
            }
            let _ = desktop.emit(json!({
                "event": "turn_finished",
                "turn": id,
                "text": prompt_text,
                "error": null,
                "cancelled": false,
            }));
            self.notify_desktop_activity(app);
            Ok(OpenClarificationOutcome::Opened)
        } else {
            match surface {
                Surface::Telegram(telegram) => {
                    match check_scope_auth(app, scope, conv, Some(surface))? {
                        ScopeAuth::Allowed(_) => (),
                        other => return Ok(OpenClarificationOutcome::AuthChanged(other)),
                    }
                    // Deliver the visible Telegram prompt BEFORE persisting pending state so a
                    // send error or mid-send policy revocation never leaves an unseen clarification
                    // that hijacks subsequent Desktop messages.
                    let ids = tokio::select! {
                        biased;
                        () = wait_scope_invalidated(app, scope, conv, Some(&telegram.chat)) => {
                            return Ok(OpenClarificationOutcome::Dropped);
                        }
                        res = telegram.send_plain(&prompt_text, tg_message_id) => res?,
                    };
                    let _clar = space_state.clarification_lock.lock().await;
                    if !matches!(
                        check_scope_auth(app, scope, conv, Some(surface))?,
                        ScopeAuth::Allowed(_)
                    ) {
                        return Ok(OpenClarificationOutcome::Dropped);
                    }
                    app.topics.set_clarification(&scope.space, pending).await?;
                    if let Err(error) = app
                        .topics
                        .record_clarification_sent(&scope.space, &scope.channel, &clar_id, &ids)
                        .await
                    {
                        tracing::debug!(%error, "Could not record Telegram clarification message IDs");
                    }
                    Ok(OpenClarificationOutcome::Opened)
                }
                Surface::Terminal => {
                    {
                        let _clar = space_state.clarification_lock.lock().await;
                        app.topics.set_clarification(&scope.space, pending).await?;
                    }
                    let _ = crate::terminal::print_message(&prompt_text);
                    Ok(OpenClarificationOutcome::Opened)
                }
                Surface::Desktop(_) => unreachable!(),
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_pending_clarification(
        &self,
        app: &App,
        scope: &RoutingScope,
        conv: &ConvState,
        space_state: &SpaceState,
        surface: &Surface,
        pending: &PendingClarification,
        id: &str,
        caption: &str,
        text: &str,
        attachments: &[Attachment],
        tg_message_id: Option<i64>,
        quoted_clarification: bool,
    ) -> Result<ClarificationAction, BoxError> {
        let tg_chat = match surface {
            Surface::Telegram(telegram) => Some(&telegram.chat),
            _ => None,
        };
        if attachments.is_empty() && is_cancel_phrase(caption) {
            let cleared = {
                let _clar = space_state.clarification_lock.lock().await;
                match check_scope_auth(app, scope, conv, Some(surface))? {
                    ScopeAuth::Allowed(_) => (),
                    other => return Ok(ClarificationAction::AuthChanged(other)),
                }
                let cleared = app
                    .topics
                    .clear_clarification(&scope.space, Some(&pending.id))
                    .await?;
                if cleared {
                    let _ = app
                        .topics
                        .record_dismissed_message(
                            &scope.space,
                            &pending.asked_channel,
                            &pending.original_message_id,
                            pending.created_at,
                        )
                        .await;
                    if !is_clarification_asker_authorized(app, &scope.space, pending) {
                        false
                    } else {
                        let _ = app
                            .topics
                            .record_dismissed_message(&scope.space, &scope.channel, id, now_ms())
                            .await;
                        true
                    }
                } else {
                    false
                }
            };
            if !cleared {
                return Ok(ClarificationAction::Unrelated);
            }
            if let Surface::Desktop(desktop) = surface {
                let _ = desktop.emit(json!({"event": "turn_started", "turn": id}));
                let ledger_tape = app.agent.tape(format!("{}~topics", scope.space));
                ledger_tape
                    .event(
                        DESKTOP_CLARIFICATION_OWNER_EVENT,
                        json!({
                            "message_id": id,
                            "text": caption,
                            "attachments": [],
                        }),
                    )
                    .await?;
                ledger_tape
                    .event(
                        DESKTOP_CLARIFICATION_REPLY_EVENT,
                        json!({
                            "message_id": id,
                            "text": CLARIFICATION_CANCEL_REPLY,
                        }),
                    )
                    .await?;
                let _ = desktop.emit(json!({
                    "event": "turn_finished",
                    "turn": id,
                    "text": CLARIFICATION_CANCEL_REPLY,
                    "error": null,
                    "cancelled": false,
                }));
                self.notify_desktop_activity(app);
            } else {
                match surface {
                    Surface::Telegram(telegram) => {
                        if matches!(
                            check_scope_auth(app, scope, conv, Some(surface))?,
                            ScopeAuth::Allowed(_)
                        ) {
                            let _ = telegram
                                .send_plain(CLARIFICATION_CANCEL_REPLY, tg_message_id)
                                .await;
                        }
                    }
                    Surface::Terminal => {
                        let _ = crate::terminal::print_message(CLARIFICATION_CANCEL_REPLY);
                    }
                    Surface::Desktop(_) => unreachable!(),
                }
            }
            return Ok(ClarificationAction::Handled);
        }

        let resolve_fut =
            app.topics
                .resolve_clarification(&scope.space, pending, text, quoted_clarification);
        let resolution = if scope.channel.starts_with("telegram:") {
            tokio::select! {
                biased;
                () = wait_scope_invalidated(app, scope, conv, tg_chat) => {
                    let auth = check_scope_auth(app, scope, conv, Some(surface))?;
                    return Ok(ClarificationAction::AuthChanged(auth));
                }
                res = resolve_fut => res?,
            }
        } else {
            resolve_fut.await?
        };
        match check_scope_auth(app, scope, conv, Some(surface))? {
            ScopeAuth::Allowed(_) => (),
            other => return Ok(ClarificationAction::AuthChanged(other)),
        }
        let (orig_attachments, combined_text, combined_caption, merged_attachments) = {
            let orig_attachments: Vec<Attachment> = pending
                .original_attachments
                .iter()
                .filter_map(|value| serde_json::from_value::<Attachment>(value.clone()).ok())
                .collect();
            let orig_body = attachments::model_text(&pending.original_text, &orig_attachments);
            let combined_text = if orig_body.trim().is_empty() {
                text.to_owned()
            } else if text.trim().is_empty() {
                orig_body
            } else {
                format!("{orig_body}\n\n{text}")
            };
            let combined_caption = if pending.original_text.trim().is_empty() {
                caption.to_owned()
            } else if caption.trim().is_empty() {
                pending.original_text.clone()
            } else {
                format!("{}\n\n{}", pending.original_text, caption)
            };
            let mut merged = orig_attachments.clone();
            merged.extend(attachments.iter().cloned());
            (orig_attachments, combined_text, combined_caption, merged)
        };
        let display_attachments = (!orig_attachments.is_empty()).then(|| {
            attachments
                .iter()
                .map(|file| file.info.clone())
                .collect::<Vec<_>>()
        });
        let display_text = Some(if caption.trim().is_empty() {
            text.to_owned()
        } else {
            caption.to_owned()
        });
        let original_reply_to = pending
            .original_reply_to
            .as_ref()
            .and_then(|reply| serde_json::from_value(reply.clone()).ok());

        match resolution {
            ClarificationResolution::Topic(topic_id) => {
                let claimed = {
                    let _clar = space_state.clarification_lock.lock().await;
                    match check_scope_auth(app, scope, conv, Some(surface))? {
                        ScopeAuth::Allowed(_) => (),
                        other => return Ok(ClarificationAction::AuthChanged(other)),
                    }
                    let cleared = app
                        .topics
                        .clear_clarification(&scope.space, Some(&pending.id))
                        .await?;
                    if cleared && !is_clarification_asker_authorized(app, &scope.space, pending) {
                        let _ = app
                            .topics
                            .record_dismissed_message(
                                &scope.space,
                                &pending.asked_channel,
                                &pending.original_message_id,
                                pending.created_at,
                            )
                            .await;
                        false
                    } else {
                        cleared
                    }
                };
                if !claimed {
                    return Ok(ClarificationAction::Unrelated);
                }
                app.topics
                    .record_routed_message(
                        &scope.space,
                        &pending.asked_channel,
                        topic_id,
                        &pending.original_message_id,
                        &pending.original_text,
                        pending.created_at,
                    )
                    .await?;
                let topic = app
                    .topics
                    .record_owner_message(
                        &scope.space,
                        &scope.channel,
                        topic_id,
                        id,
                        &combined_text,
                    )
                    .await?;
                Ok(ClarificationAction::Routed(Box::new(ClarificationRouted {
                    topic,
                    text: combined_text,
                    caption: combined_caption,
                    display_text,
                    display_attachments,
                    attachments: merged_attachments,
                    reply_to: original_reply_to,
                })))
            }
            ClarificationResolution::Neither => {
                let claimed = {
                    let _clar = space_state.clarification_lock.lock().await;
                    match check_scope_auth(app, scope, conv, Some(surface))? {
                        ScopeAuth::Allowed(_) => (),
                        other => return Ok(ClarificationAction::AuthChanged(other)),
                    }
                    let cleared = app
                        .topics
                        .clear_clarification(&scope.space, Some(&pending.id))
                        .await?;
                    if cleared && !is_clarification_asker_authorized(app, &scope.space, pending) {
                        let _ = app
                            .topics
                            .record_dismissed_message(
                                &scope.space,
                                &pending.asked_channel,
                                &pending.original_message_id,
                                pending.created_at,
                            )
                            .await;
                        false
                    } else {
                        cleared
                    }
                };
                if !claimed {
                    return Ok(ClarificationAction::Unrelated);
                }
                let outcome = app
                    .topics
                    .route_in_space(
                        &scope.space,
                        RouteRequest {
                            channel: &scope.channel,
                            message_id: id,
                            text: &combined_text,
                            hint: RouteHint::New,
                            activity: &HashMap::new(),
                            memory_excerpts: &[],
                            allow_ambiguous: false,
                        },
                    )
                    .await?;
                let RouteOutcome::Selected(decision) = outcome else {
                    unreachable!("RouteHint::New never returns Ambiguous");
                };
                app.topics
                    .record_routed_message(
                        &scope.space,
                        &pending.asked_channel,
                        decision.topic_id,
                        &pending.original_message_id,
                        &pending.original_text,
                        pending.created_at,
                    )
                    .await?;
                let topic = app
                    .topics
                    .get(&scope.space, decision.topic_id)
                    .await?
                    .ok_or("Routed topic is missing")?;
                Ok(ClarificationAction::Routed(Box::new(ClarificationRouted {
                    topic,
                    text: combined_text,
                    caption: combined_caption,
                    display_text,
                    display_attachments,
                    attachments: merged_attachments,
                    reply_to: original_reply_to,
                })))
            }
            ClarificationResolution::Unrelated => {
                {
                    let _clar = space_state.clarification_lock.lock().await;
                    match check_scope_auth(app, scope, conv, Some(surface))? {
                        ScopeAuth::Allowed(_) => (),
                        other => return Ok(ClarificationAction::AuthChanged(other)),
                    }
                    if app
                        .topics
                        .clear_clarification(&scope.space, Some(&pending.id))
                        .await?
                    {
                        let _ = app
                            .topics
                            .record_dismissed_message(
                                &scope.space,
                                &pending.asked_channel,
                                &pending.original_message_id,
                                pending.created_at,
                            )
                            .await;
                    }
                }
                Ok(ClarificationAction::Unrelated)
            }
        }
    }

    async fn command_topic(app: &App, space: &str, hint: RouteHint) -> Result<TopicInfo, BoxError> {
        if let RouteHint::Topic(id) = hint {
            return app
                .topics
                .get(space, id)
                .await?
                .ok_or_else(|| format!("Unknown topic {id}").into());
        }
        Ok(app
            .topics
            .list(space, true)
            .await?
            .into_iter()
            .next()
            .unwrap_or_else(|| default_topic(space)))
    }

    pub(super) async fn deliver_approval(
        &self,
        app: &Arc<App>,
        channel: &str,
        thread_tape: &str,
        source_tape: &str,
        reply_to: Option<i64>,
        take_update: impl FnOnce() -> Option<ApprovalUpdate>,
    ) {
        let conv = self.0.channels.lock().unwrap().get(channel).cloned();
        let Some(conv) = conv else {
            tracing::debug!("Approval follow-up dropped because the conversation is unavailable");
            return;
        };
        let resolved = async {
            match app
                .owner_scope
                .resolve_tape_topic(&app.topics, channel, thread_tape)
                .await?
            {
                TapeTopic::Found { space, topic } => Ok::<_, BoxError>(Some((space, topic))),
                TapeTopic::Forbidden => {
                    tracing::warn!(
                        channel,
                        thread_tape,
                        "Dropping owner-space approval follow-up for unauthorized channel"
                    );
                    Ok(None)
                }
                TapeTopic::NotFound => {
                    let fallback_space = app
                        .owner_scope
                        .lookup_space_readonly(&app.topics, app.store.as_ref(), channel)
                        .await?;
                    let topic = app
                        .topics
                        .get(&fallback_space, 1)
                        .await?
                        .unwrap_or_else(|| default_topic(channel));
                    Ok(Some((fallback_space, topic)))
                }
            }
        }
        .await;
        let Ok(Some((space, topic))) = resolved else {
            tracing::debug!("Could not resolve the originating topic for an approval follow-up");
            return;
        };

        let space_state = self.space(&space);
        let notify_desktop = space == OWNER_SPACE || channel == DESKTOP_TAPE;
        {
            let channel_state = conv.state.lock().unwrap();
            let Some(surface) = channel_state
                .surface
                .clone()
                .filter(|_| channel_state.accepting)
            else {
                tracing::debug!(
                    "Approval follow-up dropped because the conversation is unavailable"
                );
                return;
            };
            let mut topics = space_state.topics.lock().unwrap();
            if !is_turn_authorized_sync(app, &space, channel, &surface, &conv) {
                tracing::warn!(
                    channel,
                    thread_tape,
                    "Dropping approval follow-up for no-longer-authorized channel"
                );
                return;
            }
            // Take the batch under the topic lock so a concurrent stop can drop it.
            let Some(update) = take_update() else { return };
            if let Some(mcp) = &app.mcp {
                mcp.transfer_tabs(source_tape, &topic.tape);
            }
            let topic_id = topic.id;
            let slot = topics.entry(topic_id).or_default();
            let mut update =
                if let Some(running) = slot.running.as_ref().filter(|running| running.accepting) {
                    match app.approvals.enqueue_turn(
                        app,
                        channel,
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
                channel: channel.to_owned(),
                conv: conv.clone(),
                text: update.text,
                caption: String::new(),
                display_text: None,
                display_attachments: None,
                attachments: Vec::new(),
                topic,
                tg_message_id: reply_to,
                original_tg_message_id: None,
                reply_to: None,
                trigger_seq: conv.owner_seq.load(SeqCst),
                arrival_reply_epoch: conv.reply_seq.load(SeqCst),
                surface,
                command: false,
                internal_approval: Some(update.meta),
                resume_mode: None,
                interjected_emitted: AtomicBool::new(false),
            });
            self.enqueue_job(app, &space, &space_state, slot, job);
            space_state.changed.notify_waiters();
        }
        if notify_desktop {
            self.notify_desktop_activity(app);
        }
    }

    fn enqueue(
        &self,
        app: &Arc<App>,
        space: &str,
        space_state: &Arc<SpaceState>,
        job: Arc<QueuedTurn>,
    ) -> bool {
        let topic_id = job.topic_id();
        let notify_desktop = space == OWNER_SPACE || job.channel == DESKTOP_TAPE;
        {
            let mut topics = space_state.topics.lock().unwrap();
            if !is_turn_authorized_sync(app, space, &job.channel, &job.surface, &job.conv) {
                return false;
            }
            let slot = topics.entry(topic_id).or_default();
            if job.can_interject()
                && slot.inbox.is_empty()
                && let Some(running) = slot.running.as_mut().filter(|running| running.accepting)
            {
                running.receive(job);
            } else {
                self.enqueue_job(app, space, space_state, slot, job);
            }
            space_state.changed.notify_waiters();
        }
        if notify_desktop {
            self.notify_desktop_activity(app);
        }
        true
    }

    fn enqueue_job(
        &self,
        app: &Arc<App>,
        space: &str,
        space_state: &Arc<SpaceState>,
        slot: &mut TopicSlot,
        job: Arc<QueuedTurn>,
    ) {
        let topic_id = job.topic_id();
        slot.inbox.push_back(job);
        if !slot.worker_running {
            slot.worker_running = true;
            tokio::spawn(Self::worker(
                self.clone(),
                app.clone(),
                space.to_owned(),
                space_state.clone(),
                topic_id,
            ));
        }
    }

    async fn worker(
        hub: Hub,
        app: Arc<App>,
        space: String,
        space_state: Arc<SpaceState>,
        topic_id: u64,
    ) {
        while let Some(job) = space_state.front(topic_id) {
            let permit = if let Some(permits) = &job.conv.permits {
                Some(tokio::select! {
                    biased;
                    () = space_state.front_changed(topic_id, &job) => continue,
                    permit = permits.clone().acquire_owned() => permit.expect("conversation semaphore stays open"),
                })
            } else {
                None
            };
            let tape = app.agent.tape(job.topic.tape.as_str());
            let mut turn = if job.command {
                None
            } else {
                Some(tokio::select! {
                    biased;
                    () = space_state.front_changed(topic_id, &job) => continue,
                    turn = app.live.turn(tape.name()) => turn,
                })
            };
            let (complete, cancelled) = watch::channel(());
            let (start, started) = oneshot::channel();
            let display_topic = app
                .topics
                .get(&space, topic_id)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| job.topic.clone());
            let baseline = if job.command {
                Ok(0)
            } else {
                tape.entries()
                    .await
                    .map(|entries| entries.last().map_or(0, |entry| entry.id))
            };
            let start_entry_id = baseline.as_ref().copied().unwrap_or(u64::MAX);
            let stream = Arc::new(delivery::Stream::default());
            let notify_desktop = space == OWNER_SPACE || job.channel == DESKTOP_TAPE;
            let started_turn = {
                let mut topics = space_state.topics.lock().unwrap();
                let slot = topics.get_mut(&topic_id).expect("worker owns topic slot");
                if !is_front(slot, &job) || job.conv.preserving.load(SeqCst) {
                    Err(None)
                } else if !is_turn_authorized_sync(
                    &app,
                    &space,
                    &job.channel,
                    &job.surface,
                    &job.conv,
                ) {
                    let dropped = slot.inbox.pop_front();
                    space_state.changed.notify_waiters();
                    Err(dropped)
                } else {
                    slot.inbox.pop_front();
                    let active = Arc::new(delivery::TurnDelivery::new(
                        Arc::downgrade(&app),
                        space.clone(),
                        space_state.clone(),
                        app.topics.clone(),
                        app.approvals.clone(),
                        app.owner_scope.clone(),
                        job.clone(),
                        display_topic.clone(),
                        tape,
                    ));
                    let work = tokio::spawn({
                        let app = app.clone();
                        let stream = stream.clone();
                        let active = active.clone();
                        let turn = turn.take();
                        async move {
                            started.await?;
                            baseline?;
                            active.execute(&app, turn, &stream).await
                        }
                    });
                    let mut running = RunningTurn {
                        trigger: job.clone(),
                        start_entry_id,
                        active_channel: job.channel.clone(),
                        active_turn_id: job.id.clone(),
                        active_surface: job.surface.clone(),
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
                    let mut dropped_unauthorized = Vec::new();
                    while running.accepting
                        && slot
                            .inbox
                            .front()
                            .is_some_and(|message| message.can_interject())
                    {
                        let next = slot.inbox.pop_front().expect("queued message");
                        if is_turn_authorized_sync(
                            &app,
                            &space,
                            &next.channel,
                            &next.surface,
                            &next.conv,
                        ) {
                            running.receive(next);
                        } else {
                            dropped_unauthorized.push(next);
                        }
                    }
                    slot.running = Some(running);
                    let registered = app.register_turn(
                        active.tape.name(),
                        &job.channel,
                        &job.id,
                        active.clone(),
                    );
                    let _ = start.send(());
                    Ok((work, active, registered, dropped_unauthorized))
                }
            };
            let (work, active, registered, dropped_unauthorized) = match started_turn {
                Ok(started) => started,
                Err(Some(dropped)) => {
                    drop(turn);
                    drop(permit);
                    let jobs = [dropped];
                    cleanup_discarded_approval_tabs(&app, &jobs).await;
                    clear_reactions(&jobs).await;
                    continue;
                }
                Err(None) => {
                    // A shutdown drain owns the queued job. Release the tape while it claims it.
                    drop(turn);
                    if job.conv.preserving.load(SeqCst) {
                        space_state.front_changed(topic_id, &job).await;
                    }
                    continue;
                }
            };
            if !dropped_unauthorized.is_empty() {
                clear_reactions(&dropped_unauthorized).await;
            }
            if notify_desktop {
                hub.notify_desktop_activity(&app);
            }

            let mut outcome = match work.await {
                Ok(result) => Some(result),
                Err(error) if error.is_cancelled() => None,
                Err(error) => Some(Err(BoxError::from(error))),
            };
            let (mut cleanup, unabsorbed_cancelled) = {
                let mut topics = space_state.topics.lock().unwrap();
                let slot = topics.get_mut(&topic_id).expect("worker owns topic slot");
                let running = slot.running.take().expect("worker has an active turn");
                slot.finishing = Some((running.active_channel.clone(), running.cancel_notify));
                let mut cleanup = running.absorbed;
                let mut unabsorbed_cancelled = Vec::new();
                if running.cancelled {
                    outcome = None;
                }
                if outcome.is_some() {
                    for message in running.pending.into_iter().rev() {
                        message.interjected_emitted.store(false, SeqCst);
                        slot.inbox.push_front(message);
                    }
                } else {
                    for message in running.pending {
                        if !message.interjected_emitted.load(SeqCst) {
                            unabsorbed_cancelled.push(message.clone());
                        }
                        cleanup.push(message);
                    }
                }
                (cleanup, unabsorbed_cancelled)
            };
            space_state.changed.notify_waiters();

            let final_channel = active.current_channel();
            active.finish_progress(outcome.as_ref());
            active.finish_surface(outcome.as_ref(), &stream);
            for message in &unabsorbed_cancelled {
                message
                    .surface
                    .finished(message, None, &delivery::Stream::default());
            }
            registered.finish(outcome.is_some());
            if outcome.is_none()
                && let Some(mcp) = app.mcp.clone()
            {
                // A follow-up can receive tabs before its run starts.
                let tape = active.tape.name().to_owned();
                tokio::spawn(async move { mcp.cleanup_tabs(&tape).await });
            }
            drop(permit);
            if display_topic.created_at != 0
                && let Err(error) = app
                    .topics
                    .touch_in(&space, Some(&final_channel), topic_id)
                    .await
            {
                tracing::warn!(%error, "Could not record topic activity");
            }
            if space == OWNER_SPACE && job.is_owner_message() {
                app.live.reconcile().await;
            }
            if job.is_owner_message()
                && let Some(Ok(text)) = outcome
                && !text.trim().is_empty()
                && !display_topic.has_generated_title
            {
                Self::schedule_title(&app, &space, &space_state, &job, text);
            }

            if notify_desktop || final_channel == DESKTOP_TAPE {
                hub.notify_desktop_activity(&app);
            }
            cleanup.push(job);
            clear_reactions(&cleanup).await;
            space_state
                .topics
                .lock()
                .unwrap()
                .get_mut(&topic_id)
                .expect("worker owns topic slot")
                .finishing = None;
            drop(complete);
            space_state.changed.notify_waiters();
        }
    }

    fn schedule_title(
        app: &App,
        space: &str,
        space_state: &Arc<SpaceState>,
        job: &Arc<QueuedTurn>,
        reply: String,
    ) {
        let topic_id = job.topic_id();
        let mut slots = space_state.topics.lock().unwrap();
        let slot = slots.get_mut(&topic_id).expect("worker owns topic slot");
        if slot.generating_title.is_some()
            || job.conv.is_revoked()
            || job.conv.preserving.load(SeqCst)
        {
            return;
        }
        let topics = app.topics.clone();
        let space = space.to_owned();
        let space_state = space_state.clone();
        let job = job.clone();
        slot.generating_title = Some(tokio::spawn(async move {
            let result = topics
                .generate_title(&space, topic_id, &job.text, &reply)
                .await;
            if let Err(error) = result {
                tracing::debug!(%error, "Topic title generation failed");
            }
            if let Some(slot) = space_state.topics.lock().unwrap().get_mut(&topic_id) {
                slot.generating_title = None;
            }
        }));
    }

    /// Snapshot active conversation work by physical channel and topic ID from memory.
    pub(super) fn active_work(&self) -> Vec<ActiveConversationWork> {
        let spaces: Vec<_> = self.0.spaces.lock().unwrap().values().cloned().collect();
        let mut work = Vec::new();
        for space_state in spaces {
            let topics = space_state.topics.lock().unwrap();
            for (&topic_id, slot) in topics.iter() {
                let (status, conversation, tape, title, request) = if let Some(running) = slot
                    .running
                    .as_ref()
                    .filter(|run| !run.cancelled && !run.trigger.command)
                {
                    (
                        "running",
                        running.active_channel.clone(),
                        running.trigger.topic.tape.clone(),
                        running.title.clone(),
                        running.owner_request(),
                    )
                } else if let Some(job) = slot.inbox.iter().find(|job| !job.command) {
                    (
                        "queued",
                        job.channel.clone(),
                        job.topic.tape.clone(),
                        job.topic.title.clone(),
                        job.owner_request(),
                    )
                } else {
                    continue;
                };
                work.push(ActiveConversationWork {
                    conversation,
                    topic_id,
                    tape,
                    title,
                    status,
                    request: request.unwrap_or_default().to_owned(),
                });
            }
        }
        work.sort_unstable_by(|a, b| {
            (&a.conversation, a.topic_id, &a.tape).cmp(&(&b.conversation, b.topic_id, &b.tape))
        });
        work
    }

    pub(super) fn statuses(&self, space: &str) -> HashMap<u64, &'static str> {
        let space_state = self.space(space);
        let topics = space_state.topics.lock().unwrap();
        topics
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

    pub(super) fn activity(&self, app: &App, channel: &str) -> Value {
        let (sleeping, tasks_running) = app.live.activity();
        let mut turns = Vec::new();
        let mut queued = 0usize;
        for space_name in candidate_spaces(channel) {
            let Some(space_state) = self.0.spaces.lock().unwrap().get(&space_name).cloned() else {
                continue;
            };
            let topics = space_state.topics.lock().unwrap();
            for slot in topics.values() {
                if let Some(running) = &slot.running {
                    if running.active_channel == channel {
                        turns.push(running.active_turn_id.clone());
                    }
                    queued += running
                        .pending
                        .iter()
                        .filter(|job| {
                            job.channel == channel && !job.interjected_emitted.load(SeqCst)
                        })
                        .count();
                }
                queued += slot
                    .inbox
                    .iter()
                    .filter(|job| job.channel == channel)
                    .count();
            }
        }
        turns.sort_unstable();
        json!({"busy": !turns.is_empty(), "queued": queued, "sleeping": sleeping,
            "tasks_running": tasks_running, "turns": turns})
    }

    pub(super) async fn stop(&self, app: &App, channel: &str, target: StopTarget) -> Vec<String> {
        let space = app
            .owner_scope
            .lookup_space_readonly(&app.topics, app.store.as_ref(), channel)
            .await
            .unwrap_or_else(|_| channel.to_owned());
        self.stop_in_space(app, channel, &space, target, true).await
    }

    pub(super) async fn stop_in_exact_space(
        &self,
        app: &App,
        channel: &str,
        space: &str,
        target: StopTarget,
    ) -> Vec<String> {
        if space == OWNER_SPACE
            && channel.starts_with("telegram:")
            && !chat_id(channel).is_some_and(|uid| app.owner_scope.can_share_telegram_sync(uid))
        {
            return Vec::new();
        }
        self.stop_in_space(app, channel, space, target, true).await
    }

    /// Cancel a specific pending clarification in `space` only if it matches and has not expired.
    pub(super) async fn cancel_clarification(
        &self,
        app: &App,
        channel: &str,
        space: &str,
        clarification_id: &str,
    ) -> Result<bool, BoxError> {
        if space == OWNER_SPACE
            && channel.starts_with("telegram:")
            && !chat_id(channel).is_some_and(|uid| app.owner_scope.can_share_telegram_sync(uid))
        {
            return Ok(false);
        }
        let space_state = self.space(space);
        let _clar = space_state.clarification_lock.lock().await;
        if space == OWNER_SPACE
            && channel.starts_with("telegram:")
            && !chat_id(channel).is_some_and(|uid| app.owner_scope.can_share_telegram_sync(uid))
        {
            return Ok(false);
        }
        let Some(pending) = app.topics.pending_clarification(space).await? else {
            return Ok(false);
        };
        if pending.id != clarification_id {
            return Ok(false);
        }
        let expired = now_ms().saturating_sub(pending.created_at) >= CLARIFICATION_TTL_MS;
        let cleared = app
            .topics
            .clear_clarification(space, Some(&pending.id))
            .await?;
        if cleared {
            let _ = app
                .topics
                .record_dismissed_message(
                    space,
                    &pending.asked_channel,
                    &pending.original_message_id,
                    pending.created_at,
                )
                .await;
        }
        Ok(cleared && !expired)
    }

    /// Clear any pending clarifications created by `channel` across [`OWNER_SPACE`] and its
    /// channel-scoped spaces without waiting on `route_lock`.
    pub(super) async fn clear_clarifications_for_channel(&self, app: &App, channel: &str) {
        let mut spaces = vec![OWNER_SPACE.to_owned()];
        if channel != OWNER_SPACE {
            spaces.push(channel.to_owned());
        }
        if channel.starts_with("telegram:") {
            spaces.push(format!("{channel}~isolated"));
        }
        for space in spaces {
            let space_state = self.space(&space);
            let _clar = space_state.clarification_lock.lock().await;
            self.clear_channel_clarification_locked(app, &space, channel)
                .await;
        }
    }

    async fn clear_channel_clarification_locked(&self, app: &App, space: &str, channel: &str) {
        if let Ok(Some(pending)) = app.topics.pending_clarification(space).await
            && pending.asked_channel == channel
            && app
                .topics
                .clear_clarification(space, Some(&pending.id))
                .await
                .unwrap_or(false)
        {
            let _ = app
                .topics
                .record_dismissed_message(
                    space,
                    &pending.asked_channel,
                    &pending.original_message_id,
                    pending.created_at,
                )
                .await;
        }
    }

    async fn stop_in_space(
        &self,
        app: &App,
        channel: &str,
        space: &str,
        target: StopTarget,
        explicit_stop: bool,
    ) -> Vec<String> {
        let mut all_ids = Vec::new();
        for candidate in stop_candidate_spaces(channel, space, &target, explicit_stop) {
            let space_state = self.space(&candidate);
            if explicit_stop && matches!(target, StopTarget::All) {
                let _clar = space_state.clarification_lock.lock().await;
                let owner_authorized = !channel.starts_with("telegram:")
                    || chat_id(channel)
                        .is_some_and(|uid| app.owner_scope.can_share_telegram_sync(uid));
                if let Ok(Some(pending)) = app.topics.pending_clarification(&candidate).await
                    && (pending.asked_channel == channel
                        || (candidate == OWNER_SPACE && space == OWNER_SPACE && owner_authorized))
                {
                    let expired =
                        now_ms().saturating_sub(pending.created_at) >= CLARIFICATION_TTL_MS;
                    if app
                        .topics
                        .clear_clarification(&candidate, Some(&pending.id))
                        .await
                        .unwrap_or(false)
                    {
                        let _ = app
                            .topics
                            .record_dismissed_message(
                                &candidate,
                                &pending.asked_channel,
                                &pending.original_message_id,
                                pending.created_at,
                            )
                            .await;
                        if !expired {
                            all_ids.push("clarification".to_owned());
                        }
                    }
                }
            }
            let thread = if let StopTarget::Topic(id) = &target {
                app.topics
                    .get(&candidate, *id)
                    .await
                    .ok()
                    .flatten()
                    .map(|topic| topic.tape)
            } else {
                None
            };
            let owner_authorized = !channel.starts_with("telegram:")
                || chat_id(channel).is_some_and(|uid| app.owner_scope.can_share_telegram_sync(uid));
            let allow_cross_channel = explicit_stop
                && candidate == OWNER_SPACE
                && space == OWNER_SPACE
                && owner_authorized
                && matches!(target, StopTarget::Topic(_));
            let cancelled = space_state.cancel(
                app,
                channel,
                &target,
                thread.as_deref(),
                allow_cross_channel,
                true,
            );
            all_ids.extend(cancelled.ids.clone());
            self.finish_cancelled(app, cancelled).await;
        }
        all_ids.sort_unstable();
        all_ids.dedup();
        if channel == DESKTOP_TAPE || space == OWNER_SPACE {
            self.notify_desktop_activity(app);
        }
        all_ids
    }

    async fn finish_cancelled(&self, app: &App, mut cancelled: Cancelled) {
        for job in &cancelled.queued {
            job.surface
                .finished(job, None, &delivery::Stream::default());
        }
        if !cancelled.queued.is_empty() {
            self.notify_desktop_activity(app);
        }
        let _ = time::timeout(CLEANUP_GRACE, async {
            tokio::join!(clear_reactions(&cancelled.queued), async {
                for done in &mut cancelled.running {
                    let _ = done.changed().await;
                }
            });
        })
        .await;
        cleanup_discarded_approval_tabs(app, &cancelled.queued).await;
    }

    pub(super) async fn cancel_conversation(&self, app: &App, channel: &str) {
        let conv = self.conversation(channel);
        conv.revoke(app, channel);
        let mut spaces = vec![OWNER_SPACE.to_owned()];
        if channel != OWNER_SPACE {
            spaces.push(channel.to_owned());
        }
        if channel.starts_with("telegram:") {
            spaces.push(format!("{channel}~isolated"));
        }
        for space in spaces {
            let space_state = self.space(&space);
            // Abort running/queued turns immediately without blocking on `route_lock`.
            let cancelled = space_state.cancel(app, channel, &StopTarget::All, None, false, true);
            if channel.starts_with("telegram:") {
                let _clar = space_state.clarification_lock.lock().await;
                self.clear_channel_clarification_locked(app, &space, channel)
                    .await;
            }
            self.finish_cancelled(app, cancelled).await;
        }
        if channel.starts_with("telegram:") {
            let channel = channel.to_owned();
            app.discard_pending(move |turn| turn.channel == channel)
                .await;
        }
        self.notify_desktop_activity(app);
    }

    /// Immediately revoke and abort all in-flight turns, queued messages, clarifications, and
    /// open approvals for every channel starting with `prefix` without waiting on `route_lock`
    /// or graceful draining (used when Telegram is disabled).
    pub(super) async fn cancel_prefix(&self, app: &App, prefix: &str) {
        let channels: Vec<_> = self
            .0
            .channels
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name.starts_with(prefix))
            .map(|(name, conv)| (name.clone(), conv.clone()))
            .collect();
        for (name, conv) in &channels {
            conv.revoke(app, name);
        }
        let spaces: Vec<_> = self
            .0
            .spaces
            .lock()
            .unwrap()
            .iter()
            .map(|(name, space)| (name.clone(), space.clone()))
            .collect();
        let mut space_names = HashSet::new();
        for (space_name, space_state) in spaces {
            space_names.insert(space_name.clone());
            let cancelled =
                space_state.cancel_channels(app, |channel| channel.starts_with(prefix), false);
            {
                let _clar = space_state.clarification_lock.lock().await;
                if let Ok(Some(pending)) = app.topics.pending_clarification(&space_name).await
                    && pending.asked_channel.starts_with(prefix)
                    && app
                        .topics
                        .clear_clarification(&space_name, Some(&pending.id))
                        .await
                        .unwrap_or(false)
                {
                    let _ = app
                        .topics
                        .record_dismissed_message(
                            &space_name,
                            &pending.asked_channel,
                            &pending.original_message_id,
                            pending.created_at,
                        )
                        .await;
                }
            }
            if !cancelled.ids.is_empty()
                || !cancelled.queued.is_empty()
                || !cancelled.running.is_empty()
            {
                self.finish_cancelled(app, cancelled).await;
            }
        }
        if !space_names.contains(OWNER_SPACE) {
            let space_state = self.space(OWNER_SPACE);
            let _clar = space_state.clarification_lock.lock().await;
            if let Ok(Some(pending)) = app.topics.pending_clarification(OWNER_SPACE).await
                && pending.asked_channel.starts_with(prefix)
                && app
                    .topics
                    .clear_clarification(OWNER_SPACE, Some(&pending.id))
                    .await
                    .unwrap_or(false)
            {
                let _ = app
                    .topics
                    .record_dismissed_message(
                        OWNER_SPACE,
                        &pending.asked_channel,
                        &pending.original_message_id,
                        pending.created_at,
                    )
                    .await;
            }
        }
        let discarded_prefix = prefix.to_owned();
        app.discard_pending(move |turn| turn.channel.starts_with(&discarded_prefix))
            .await;
        self.notify_desktop_activity(app);
    }

    /// Cancel only [`OWNER_SPACE`] in-flight turns, queued messages, clarifications, and open
    /// approvals owned by `channel` without blocking on `route_lock` or disconnecting the
    /// channel's isolated surface.
    pub(super) async fn cancel_owner_channel(&self, app: &App, channel: &str) {
        let owner_threads: HashSet<String> = app
            .topics
            .list(OWNER_SPACE, true)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|topic| topic.tape)
            .collect();
        app.approvals.cancel_owner_channel(channel, &owner_threads);
        let space_state = self.space(OWNER_SPACE);
        // Abort running/queued owner turns immediately without waiting on `route_lock`.
        let cancelled = space_state.cancel(app, channel, &StopTarget::All, None, false, false);
        {
            let _clar = space_state.clarification_lock.lock().await;
            self.clear_channel_clarification_locked(app, OWNER_SPACE, channel)
                .await;
        }
        self.finish_cancelled(app, cancelled).await;
        let revoked = channel.to_owned();
        app.discard_pending(move |turn| turn.channel == revoked && turn.space == OWNER_SPACE)
            .await;
        self.notify_desktop_activity(app);
    }

    /// Abort any in-flight or queued Telegram turns whose sender is no longer permitted by the
    /// live allowlist (covering group chats where one member is revoked while other members stay).
    pub(super) async fn cancel_unauthorized_telegram(&self, app: &App, allowed: &HashSet<i64>) {
        let spaces: Vec<_> = self.0.spaces.lock().unwrap().values().cloned().collect();
        for space_state in spaces {
            let cancelled = space_state.cancel_unauthorized_telegram(app);
            if !cancelled.ids.is_empty()
                || !cancelled.queued.is_empty()
                || !cancelled.running.is_empty()
            {
                self.finish_cancelled(app, cancelled).await;
            }
        }
        let allowed = allowed.clone();
        app.discard_pending(move |turn| {
            turn.channel.starts_with("telegram:")
                && turn
                    .telegram_route()
                    .is_none_or(|(_, sender)| !allowed.contains(&sender))
        })
        .await;
        self.notify_desktop_activity(app);
    }

    pub(super) async fn wait_idle(&self, channel: &str) {
        for space_name in candidate_spaces(channel) {
            let space = self.space(&space_name);
            if space_name == OWNER_SPACE && channel != OWNER_SPACE {
                space.wait_idle_for_channel(channel).await;
            } else {
                space.wait_idle().await;
            }
        }
    }

    pub(super) fn disconnect_prefix(&self, app: &App, prefix: &str) {
        for (name, conv) in self.0.channels.lock().unwrap().iter() {
            if name.starts_with(prefix) {
                conv.disconnect(app, name);
            }
        }
    }

    fn find_turn_in_space(&self, space: &str, channel: &str, id: &str) -> Option<Arc<QueuedTurn>> {
        self.0
            .spaces
            .lock()
            .unwrap()
            .get(space)
            .cloned()?
            .find_turn(channel, id)
    }
}

fn candidate_spaces(channel: &str) -> Vec<String> {
    if channel == OWNER_SPACE {
        vec![OWNER_SPACE.into()]
    } else if channel == CLI_TAPE {
        vec![CLI_TAPE.into()]
    } else if channel.starts_with("telegram:") {
        vec![
            channel.to_owned(),
            format!("{channel}~isolated"),
            OWNER_SPACE.into(),
        ]
    } else {
        vec![channel.to_owned(), OWNER_SPACE.into()]
    }
}

fn stop_candidate_spaces(
    channel: &str,
    space: &str,
    target: &StopTarget,
    explicit_stop: bool,
) -> Vec<String> {
    // Topic IDs are space-local integers: never apply a topic ID from one space to another.
    if matches!(target, StopTarget::Topic(_)) {
        return vec![space.to_owned()];
    }
    let mut spaces = vec![space.to_owned()];
    if space != channel {
        spaces.push(channel.to_owned());
    }
    if channel.starts_with("telegram:") {
        let isolated = format!("{channel}~isolated");
        if !spaces.iter().any(|item| item == &isolated) {
            spaces.push(isolated);
        }
    }
    if !explicit_stop && channel != CLI_TAPE && !spaces.iter().any(|item| item == OWNER_SPACE) {
        spaces.push(OWNER_SPACE.to_owned());
    }
    spaces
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
        last_channel: None,
        last_owner_channel: None,
        last_owner_at: 0,
    }
}

fn build_topic_work(
    app: &App,
    space_state: &SpaceState,
    topics: &[TopicInfo],
) -> HashMap<u64, TopicWork> {
    let mut work: HashMap<u64, TopicWork> = space_state
        .topic_activity()
        .into_iter()
        .map(|(id, activity)| (id, TopicWork::foreground(activity)))
        .collect();
    let tape_to_topic: HashMap<&str, u64> = topics
        .iter()
        .map(|topic| (topic.tape.as_str(), topic.id))
        .collect();
    for task in app.live.running_tasks() {
        if let Some(thread) = task.thread.as_deref()
            && let Some(&topic_id) = tape_to_topic.get(thread)
        {
            let summary = format!("#{} {}", task.id, clip_line(&task.prompt, 80));
            work.entry(topic_id)
                .or_default()
                .background_tasks
                .push(summary);
        }
    }
    for (thread, count) in app.approvals.pending_threads() {
        if let Some(&topic_id) = tape_to_topic.get(thread.as_str()) {
            work.entry(topic_id).or_default().pending_approvals += count;
        }
    }
    work
}

fn clip_line(text: &str, max_chars: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn format_clarification_prompt(candidates: &[ClarificationCandidate]) -> String {
    let mut lines = vec!["你是指下面哪一件，还是想新开一件事？".to_owned()];
    for (idx, candidate) in candidates.iter().enumerate() {
        let raw = candidate.label.trim();
        let label = if raw.is_empty() || raw == "新话题" {
            "前面那件事"
        } else {
            raw
        };
        lines.push(format!("{}. {}", idx + 1, label));
    }
    lines.push("直接回复序号或名称就行；如果都不是，我会另起一项；不需要了也可以说“取消”。".into());
    lines.join("\n")
}

fn is_cancel_phrase(text: &str) -> bool {
    let trimmed = text
        .trim()
        .trim_matches(|ch: char| {
            matches!(
                ch,
                '.' | '!' | '?' | '。' | '！' | '？' | '，' | ',' | ' ' | '\t' | '\n' | '\r'
            )
        })
        .to_ascii_lowercase();
    matches!(
        trimmed.as_str(),
        "取消"
            | "取消吧"
            | "不用了"
            | "先不用"
            | "先不用了"
            | "算了"
            | "不用"
            | "cancel"
            | "never mind"
            | "nevermind"
            | "forget it"
    )
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl ConvState {
    fn new(name: &str) -> Self {
        let (disconnect_tx, _) = watch::channel(0);
        Self {
            permits: (name == CLI_TAPE).then(|| Arc::new(Semaphore::new(CLI_CONCURRENCY))),
            state: Mutex::new(ChannelState {
                surface: None,
                accepting: true,
            }),
            accepting_flag: AtomicBool::new(true),
            revoked_flag: AtomicBool::new(false),
            preserving: AtomicBool::new(false),
            disconnect_tx,
            owner_seq: AtomicU64::new(0),
            reply_seq: AtomicU64::new(0),
            reply_lock: AsyncMutex::default(),
        }
    }

    pub(super) fn is_accepting(&self) -> bool {
        self.accepting_flag.load(SeqCst)
    }

    pub(super) fn is_revoked(&self) -> bool {
        self.revoked_flag.load(SeqCst)
    }

    pub(super) fn subscribe_disconnect(&self) -> watch::Receiver<u64> {
        self.disconnect_tx.subscribe()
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

    fn disconnect(&self, app: &App, name: &str) {
        let mut state = self.state.lock().unwrap();
        state.accepting = false;
        state.surface = None;
        self.accepting_flag.store(false, SeqCst);
        drop(state);
        self.disconnect_tx
            .send_modify(|version| *version = version.wrapping_add(1));
        app.approvals.cancel_conversation(name);
    }

    fn revoke(&self, app: &App, name: &str) {
        self.revoked_flag.store(true, SeqCst);
        self.disconnect(app, name);
    }
}

impl SpaceState {
    fn find_turn(&self, channel: &str, id: &str) -> Option<Arc<QueuedTurn>> {
        self.topics.lock().unwrap().values().find_map(|slot| {
            slot.inbox
                .iter()
                .find(|job| job.channel == channel && job.id == id)
                .or_else(|| {
                    let turn = slot.running.as_ref()?;
                    std::iter::once(&turn.trigger)
                        .chain(&turn.pending)
                        .chain(&turn.absorbed)
                        .find(|job| job.channel == channel && job.id == id)
                })
                .cloned()
        })
    }

    fn topic_activity(&self) -> HashMap<u64, TopicActivity> {
        self.topics
            .lock()
            .unwrap()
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
        let mut topics = self.topics.lock().unwrap();
        let slot = topics.get_mut(&topic).expect("worker owns topic slot");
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
            if !is_front(&self.topics.lock().unwrap()[&topic], job) {
                return;
            }
            changed.await;
        }
    }

    async fn wait_idle(&self) {
        loop {
            let changed = self.changed.notified();
            if self
                .topics
                .lock()
                .unwrap()
                .values()
                .all(|slot| !slot.worker_running)
            {
                return;
            }
            changed.await;
        }
    }

    async fn wait_idle_for_channel(&self, channel: &str) {
        loop {
            let changed = self.changed.notified();
            if self.topics.lock().unwrap().values().all(|slot| {
                !slot.worker_running
                    || (slot
                        .running
                        .as_ref()
                        .is_none_or(|run| !run.involves_channel(channel))
                        && slot.inbox.iter().all(|job| job.channel != channel))
            }) {
                return;
            }
            changed.await;
        }
    }

    async fn wait_idle_for_prefix(&self, prefix: &str, save_pending: bool) {
        loop {
            let changed = self.changed.notified();
            if self.topics.lock().unwrap().values().all(|slot| {
                !slot.worker_running
                    || (slot.running.as_ref().is_none_or(|run| {
                        !run.active_channel.starts_with(prefix)
                            && (save_pending
                                || !run
                                    .pending
                                    .iter()
                                    .any(|job| job.channel.starts_with(prefix)))
                    }) && (save_pending
                        || slot
                            .inbox
                            .iter()
                            .all(|job| !job.channel.starts_with(prefix))))
            }) {
                return;
            }
            changed.await;
        }
    }

    fn cancel(
        &self,
        app: &App,
        channel: &str,
        target: &StopTarget,
        thread: Option<&str>,
        allow_cross_channel: bool,
        discard_channel_batches: bool,
    ) -> Cancelled {
        let mut topics = self.topics.lock().unwrap();
        match target {
            StopTarget::All if discard_channel_batches => {
                app.approvals.discard_batches(channel, None, false)
            }
            StopTarget::All => (),
            StopTarget::Turn(turn) => {
                // Skip cancelling approvals keyed by `trigger.id` when the run has since been
                // handed off to a different active turn on the same channel (e.g. D1 -> T1 -> D2).
                let reowned_by_other_turn = topics.values().any(|slot| {
                    slot.running.as_ref().is_some_and(|running| {
                        running.active_channel == channel
                            && running.trigger.id == *turn
                            && running.active_turn_id != *turn
                    })
                });
                if !reowned_by_other_turn {
                    app.approvals.cancel_turn(channel, turn);
                }
            }
            StopTarget::Topic(_) if thread.is_some() => {
                app.approvals
                    .discard_batches(channel, thread, allow_cross_channel)
            }
            StopTarget::Topic(_) => (),
        }
        let mut cancelled = Cancelled::default();
        for (&id, slot) in topics.iter_mut() {
            if matches!(target, StopTarget::Topic(topic) if id != *topic) {
                continue;
            }
            if let Some(running) = slot.running.as_mut() {
                let matches_run = match target {
                    StopTarget::All => running.active_channel == channel,
                    StopTarget::Turn(turn) => {
                        running.active_channel == channel && &running.active_turn_id == turn
                    }
                    StopTarget::Topic(_) => {
                        allow_cross_channel || running.active_channel == channel
                    }
                };
                if matches_run {
                    running.accepting = false;
                    running.cancelled = true;
                    // Rescue unabsorbed messages from other channels (e.g. Desktop) back onto the
                    // topic inbox so cancelling one channel never cancels another channel's work.
                    if !allow_cross_channel {
                        let mut rescued = Vec::new();
                        let mut remaining = VecDeque::new();
                        for job in running.pending.drain(..) {
                            if job.channel != channel {
                                job.interjected_emitted.store(false, SeqCst);
                                rescued.push(job);
                            } else {
                                if !job.interjected_emitted.load(SeqCst) {
                                    cancelled.ids.push(job.id.clone());
                                }
                                remaining.push_back(job);
                            }
                        }
                        running.pending = remaining;
                        for job in rescued.into_iter().rev() {
                            slot.inbox.push_front(job);
                        }
                    } else {
                        for job in &running.pending {
                            if !job.interjected_emitted.load(SeqCst) {
                                cancelled.ids.push(job.id.clone());
                            }
                        }
                    }
                    app.approvals.cancel_turn_on_tape(
                        channel,
                        &running.trigger.topic.tape,
                        &running.trigger.id,
                        allow_cross_channel,
                    );
                    running.abort_handle.abort();
                    cancelled.ids.push(running.active_turn_id.clone());
                    cancelled.running.push(running.cancel_notify.clone());
                } else {
                    running.pending.retain(|job| {
                        if job.interjected_emitted.load(SeqCst) {
                            return true;
                        }
                        let matches_job = match target {
                            StopTarget::All => job.channel == channel,
                            StopTarget::Turn(turn) => job.channel == channel && &job.id == turn,
                            StopTarget::Topic(_) => allow_cross_channel || job.channel == channel,
                        };
                        if !matches_job {
                            return true;
                        }
                        cancelled.ids.push(job.id.clone());
                        cancelled.queued.push(job.clone());
                        false
                    });
                }
            }
            slot.inbox.retain(|job| {
                let matches_job = match target {
                    StopTarget::All => job.channel == channel,
                    StopTarget::Turn(turn) => job.channel == channel && &job.id == turn,
                    StopTarget::Topic(_) => allow_cross_channel || job.channel == channel,
                };
                if !matches_job {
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

    fn cancel_channels(
        &self,
        app: &App,
        matches: impl Fn(&str) -> bool,
        save_pending: bool,
    ) -> Cancelled {
        let mut topics = self.topics.lock().unwrap();
        let mut cancelled = Cancelled::default();
        for slot in topics.values_mut() {
            if save_pending
                && let Some((channel, done)) = &slot.finishing
                && matches(channel)
            {
                cancelled.running.push(done.clone());
            }
            if save_pending && let Some(checkpoint) = ShutdownWork::capture(slot, &matches) {
                cancelled.checkpoints.push(checkpoint);
            }
            if let Some(running) = slot.running.as_mut() {
                if matches(&running.active_channel) {
                    running.accepting = false;
                    running.cancelled = true;
                    let mut rescued = Vec::new();
                    let mut remaining = VecDeque::new();
                    for job in running.pending.drain(..) {
                        if !matches(&job.channel) {
                            job.interjected_emitted.store(false, SeqCst);
                            rescued.push(job);
                        } else {
                            if !job.interjected_emitted.load(SeqCst) {
                                cancelled.ids.push(job.id.clone());
                            }
                            remaining.push_back(job);
                        }
                    }
                    running.pending = remaining;
                    for job in rescued.into_iter().rev() {
                        slot.inbox.push_front(job);
                    }
                    app.approvals.cancel_turn_on_tape(
                        &running.active_channel,
                        &running.trigger.topic.tape,
                        &running.trigger.id,
                        true,
                    );
                    running.abort_handle.abort();
                    cancelled.ids.push(running.active_turn_id.clone());
                    cancelled.running.push(running.cancel_notify.clone());
                } else {
                    running.pending.retain(|job| {
                        if !matches(&job.channel) {
                            return true;
                        }
                        cancelled.ids.push(job.id.clone());
                        cancelled.queued.push(job.clone());
                        false
                    });
                }
            }
            slot.inbox.retain(|job| {
                if !matches(&job.channel) {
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

    fn cancel_unauthorized_telegram(&self, app: &App) -> Cancelled {
        let is_unauthorized = |surface: &Surface| matches!(surface, Surface::Telegram(telegram) if !telegram.chat.is_authorized());
        let mut topics = self.topics.lock().unwrap();
        let mut cancelled = Cancelled::default();
        for slot in topics.values_mut() {
            if let Some(running) = slot.running.as_mut() {
                if is_unauthorized(&running.active_surface) {
                    running.accepting = false;
                    running.cancelled = true;
                    let mut rescued = Vec::new();
                    let mut remaining = VecDeque::new();
                    for job in running.pending.drain(..) {
                        if !is_unauthorized(&job.surface) {
                            job.interjected_emitted.store(false, SeqCst);
                            rescued.push(job);
                        } else {
                            remaining.push_back(job);
                        }
                    }
                    running.pending = remaining;
                    for job in rescued.into_iter().rev() {
                        slot.inbox.push_front(job);
                    }
                    app.approvals.cancel_turn_on_tape(
                        &running.active_channel,
                        &running.trigger.topic.tape,
                        &running.trigger.id,
                        true,
                    );
                    running.abort_handle.abort();
                    cancelled.ids.push(running.active_turn_id.clone());
                    cancelled.running.push(running.cancel_notify.clone());
                } else {
                    running.pending.retain(|job| {
                        if !is_unauthorized(&job.surface) {
                            return true;
                        }
                        cancelled.ids.push(job.id.clone());
                        cancelled.queued.push(job.clone());
                        false
                    });
                }
            }
            slot.inbox.retain(|job| {
                if !is_unauthorized(&job.surface) {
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
    checkpoints: Vec<ShutdownWork>,
}

async fn cleanup_discarded_approval_tabs(app: &App, jobs: &[Arc<QueuedTurn>]) {
    let Some(mcp) = &app.mcp else { return };
    let tapes: HashSet<_> = jobs
        .iter()
        .filter(|job| job.internal_approval.is_some())
        .map(|job| job.topic.tape.as_str())
        .collect();
    for tape in tapes {
        mcp.cleanup_tabs(tape).await;
    }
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
