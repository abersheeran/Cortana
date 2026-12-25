use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    fs::{File, OpenOptions, TryLockError},
    future::Future,
    sync::{Arc, Mutex, Weak},
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use sha2::{Digest, Sha256};
use tokio::{
    sync::{Mutex as AsyncMutex, OnceCell},
    task::JoinSet,
    time::{self, Instant},
};

use crate::{
    ActionStatus, ActionableMessage, ArchiveError, Assessment, CachedDoc, Chat, CliError, Identity,
    LarkArchive, LarkCli, LarkConfig, Message, now,
    resources::{DocumentLink, document_link, document_links, resources},
};

const QUOTA_WINDOW: u64 = 6 * 3600;
const PAGE_LIMIT: usize = 4;
const MAX_PAGE_LIMIT: usize = 64;
const PRE_SEND_OVERLAP: i64 = 60;
const MAX_PREFETCH_DOCS_PER_POLL: usize = 3;
const MAX_FAILED_DOCS: usize = 512;

/// A poll, refresh, or reply failure.
#[derive(Debug)]
pub enum PollError {
    /// The configured CLI is missing.
    CliMissing,
    /// The user must log in, restore scopes, or switch back to the archived account.
    Unauthorized(String),
    /// A temporary failure.
    Transient {
        /// Short diagnostic.
        message: String,
        /// Optional server-requested delay.
        retry_after: Option<Duration>,
    },
    /// A local configuration, archive, or nontransient CLI failure.
    Local(String),
}

impl fmt::Display for PollError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CliMissing => CliError::CliMissing.fmt(f),
            Self::Unauthorized(reason) => write!(
                f,
                "飞书用户身份不可用，请检查 lark-cli 登录状态及权限。{reason}"
            ),
            Self::Transient { message, .. } | Self::Local(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for PollError {}

impl From<CliError> for PollError {
    fn from(error: CliError) -> Self {
        match error {
            CliError::CliMissing => Self::CliMissing,
            CliError::Unauthorized(reason) => Self::Unauthorized(reason),
            CliError::Transient {
                message,
                retry_after,
            } => Self::Transient {
                message,
                retry_after,
            },
            CliError::Other(message) => Self::Local(message),
        }
    }
}

impl From<ArchiveError> for PollError {
    fn from(error: ArchiveError) -> Self {
        Self::Local(error.to_string())
    }
}

impl PollError {
    /// Whether polling cannot continue until the owner fixes the CLI or identity.
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::CliMissing | Self::Unauthorized(_))
    }
}

/// Observable state changes in the polling loop.
#[derive(Debug)]
pub enum PollStatus {
    /// The local user is identified and polling is active.
    Connected {
        /// The local Lark user.
        identity: Identity,
    },
    /// A temporary error delayed the next polling attempt.
    Retrying {
        /// The failure causing the delay.
        error: PollError,
        /// Wall-clock time of the next attempt.
        retry_at: SystemTime,
    },
}

/// Result of rechecking a proposed reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreSendDecision {
    /// The action is still eligible to send.
    Proceed,
    /// A peer sent another relevant message.
    PeerSentNewMessage,
    /// The target is already resolved or has a recorded reply.
    AlreadyHandled,
    /// The chat has reached its six-hour automatic limit.
    QuotaExceeded,
    /// Settings or the target's provenance forbid this reply.
    PolicyBlocked,
}

impl fmt::Display for PreSendDecision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Proceed => "可以发送。",
            Self::PeerSentNewMessage => "对方又发了消息，请重新查看会话。",
            Self::AlreadyHandled => "该消息已经处理。",
            Self::QuotaExceeded => "该会话已达到六小时自动代答次数上限。",
            Self::PolicyBlocked => "当前飞书通道设置或消息类型禁止发送。",
        })
    }
}

/// Result of a guarded reply.
#[derive(Debug, PartialEq, Eq)]
pub enum ReplyOutcome {
    /// A reply was sent and archived.
    Sent(String),
    /// The refresh or current action prevented sending.
    Blocked(PreSendDecision),
}

/// Application callbacks for poll results. The transport has no model or agent dependency.
#[async_trait]
pub trait Handler: Send + Sync {
    /// Observe a batch of newly archived messages.
    fn on_messages_archived(&self, new_count: usize);

    /// Consider one latest actionable message from a chat.
    ///
    /// Update its action before returning success so the poller can pick up newer pending work.
    async fn handle_actionable(
        &self,
        item: ActionableMessage,
        client: &LarkClient,
    ) -> Result<(), PollError>;
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SendMode {
    Auto,
    Manual { allow_done: bool },
}

#[derive(Default)]
struct PreSendCheck {
    refreshed_at: Option<Instant>,
    start: i64,
}

/// Lark CLI, local archive, and per-chat polling and send coordination.
#[derive(Clone)]
pub struct LarkClient(Arc<Inner>);

struct Inner {
    config: LarkConfig,
    cli: LarkCli,
    archive: LarkArchive,
    identity: OnceCell<Identity>,
    chats: Mutex<HashMap<String, Arc<AsyncMutex<PreSendCheck>>>>,
    observer: Mutex<Option<Weak<dyn Handler>>>,
    docs: AsyncMutex<()>,
    failed_docs: Mutex<HashMap<String, Instant>>,
}

impl LarkClient {
    /// Validate settings and open the archive without calling the CLI.
    pub async fn open(config: LarkConfig) -> Result<Self, PollError> {
        config
            .validate()
            .map_err(|error| PollError::Local(error.to_owned()))?;
        let archive = LarkArchive::open(&config.data_dir).await?;
        Ok(Self(Arc::new(Inner {
            cli: LarkCli::new(config.clone()),
            config,
            archive,
            identity: OnceCell::new(),
            chats: Mutex::new(HashMap::new()),
            observer: Mutex::new(None),
            docs: AsyncMutex::new(()),
            failed_docs: Mutex::new(HashMap::new()),
        })))
    }

    /// The settings currently used by this client.
    pub fn config(&self) -> &LarkConfig {
        &self.0.config
    }

    /// Access the archive for this client.
    pub fn archive(&self) -> &LarkArchive {
        &self.0.archive
    }

    /// Check the CLI user and bind the archive to that user's open ID.
    pub async fn identify(&self) -> Result<Identity, PollError> {
        self.0
            .identity
            .get_or_try_init(|| async {
                let identity = self.0.cli.whoami().await?;
                if !self.0.archive.bind_owner(&identity.open_id).await? {
                    return Err(PollError::Unauthorized(
                        "此归档属于另一个飞书用户，请切换回原账户或使用其他数据目录。".into(),
                    ));
                }
                Ok(identity)
            })
            .await
            .cloned()
    }

    async fn verify_identity(&self) -> Result<Identity, PollError> {
        let Some(expected) = self.0.identity.get() else {
            return self.identify().await;
        };
        let actual = self.0.cli.whoami().await?;
        if actual.open_id != expected.open_id {
            return Err(PollError::Unauthorized(
                "当前飞书用户已切换，请检查登录后重启通道。".into(),
            ));
        }
        Ok(actual)
    }

    /// Poll immediately, then at the configured intervals, until stopped.
    pub async fn run_identified(
        &self,
        handler: Arc<dyn Handler>,
        status: impl Fn(PollStatus) + Send + Sync,
        stop: impl Future<Output = ()> + Send,
    ) -> Result<(), PollError> {
        *self.0.observer.lock().expect("observer lock") = Some(Arc::downgrade(&handler));
        tokio::select! {
            biased;
            () = stop => Ok(()),
            result = self.run(&handler, status) => result,
        }
    }

    async fn run(
        &self,
        handler: &Arc<dyn Handler>,
        status: impl Fn(PollStatus),
    ) -> Result<(), PollError> {
        let mut connected = false;
        let mut announced = false;
        let mut delay = Duration::from_secs(1);
        let mut next_full = Instant::now();
        let mut next_poll = next_full;
        let mut queued = VecDeque::<String>::new();
        let mut scheduled = HashSet::new();
        let mut reschedule = HashSet::new();
        let mut jobs = JoinSet::new();
        loop {
            while jobs.len() < self.config().poll_concurrency {
                let Some(chat_id) = queued.pop_front() else {
                    break;
                };
                let (client, handler) = (self.clone(), handler.clone());
                jobs.spawn(async move {
                    let mut handled = None;
                    let result = async {
                        if let Some(item) = client.archive().latest_actionable(&chat_id).await? {
                            handled = Some(item.message.message_id.clone());
                            handler.handle_actionable(item, &client).await?;
                        }
                        Ok::<_, PollError>(())
                    }
                    .await;
                    (chat_id, handled, result)
                });
            }
            let result = tokio::select! {
                biased;
                Some(job) = jobs.join_next() => {
                    let (chat_id, handled, result) = job.map_err(|error| PollError::Local(error.to_string()))?;
                    let polled_again = reschedule.remove(&chat_id);
                    match result {
                        Ok(())
                            if polled_again
                                || self
                                    .archive()
                                    .has_pending(&chat_id, handled.as_deref())
                                    .await? =>
                        {
                            queued.push_back(chat_id);
                        }
                        Ok(()) => {
                            scheduled.remove(&chat_id);
                        }
                        Err(error) if error.is_terminal() => return Err(error),
                        Err(error) => {
                            scheduled.remove(&chat_id);
                            tracing::warn!(%chat_id, %error, "Lark chat action failed");
                        }
                    }
                    continue;
                }
                () = time::sleep_until(next_poll) => {
                    let started = Instant::now();
                    let full = started >= next_full;
                    async {
                        let identity = if full && announced {
                            self.verify_identity().await?
                        } else {
                            self.identify().await?
                        };
                        if !announced {
                            status(PollStatus::Connected { identity: identity.clone() });
                            announced = true;
                            connected = true;
                        }
                        let (chats, error) = self.poll_tick(full, &identity).await?;
                        if full {
                            next_full = started + Duration::from_secs(self.config().full_poll_interval_secs);
                        }
                        for chat_id in chats {
                            if scheduled.insert(chat_id.clone()) {
                                queued.push_back(chat_id);
                            } else {
                                reschedule.insert(chat_id);
                            }
                        }
                        if let Some(error) = error {
                            return Err(error);
                        }
                        if !connected {
                            status(PollStatus::Connected { identity });
                            connected = true;
                        }
                        delay = Duration::from_secs(1);
                        next_poll = (started + Duration::from_secs(self.config().poll_interval_secs)).min(next_full);
                        Ok(())
                    }.await
                }
            };
            if let Err(error) = result {
                if error.is_terminal() {
                    return Err(error);
                }
                let after = match &error {
                    PollError::Transient {
                        retry_after: Some(hint),
                        ..
                    } => delay.max(*hint),
                    _ => delay,
                };
                let deadline = Instant::now().checked_add(after);
                let after = if deadline.is_some() {
                    after
                } else {
                    Duration::from_secs(86_400)
                };
                let deadline = Instant::now() + after;
                next_poll = if connected {
                    deadline
                } else {
                    deadline.max(next_poll)
                };
                let after = next_poll.saturating_duration_since(Instant::now());
                status(PollStatus::Retrying {
                    error,
                    retry_at: SystemTime::now()
                        .checked_add(after)
                        .unwrap_or(SystemTime::now()),
                });
                connected = false;
                delay = (delay * 2).min(Duration::from_secs(120));
            }
        }
    }

    pub(crate) async fn poll_tick(
        &self,
        full: bool,
        identity: &Identity,
    ) -> Result<(Vec<String>, Option<PollError>), PollError> {
        let discovered = self.0.cli.list_chats().await?;
        let mut chats = Vec::new();
        let mut selected = HashSet::new();
        for (index, chat) in discovered.into_iter().enumerate() {
            if full
                || index < self.config().fast_poll_chats
                || self.archive().watermark(&chat.chat_id).await?.is_none()
            {
                selected.insert(chat.chat_id.clone());
                chats.push(chat);
            }
        }
        for chat in self.archive().retry_chats().await? {
            if !self.config().ignore_chat_ids.contains(&chat.chat_id)
                && selected.insert(chat.chat_id.clone())
            {
                chats.push(chat);
            }
        }
        let mut chats = chats.into_iter();
        let mut operations = JoinSet::new();
        let mut ready = Vec::new();
        let mut first_error = None;
        loop {
            while operations.len() < self.config().poll_concurrency {
                let Some(chat) = chats.next() else { break };
                let (client, identity) = (self.clone(), identity.clone());
                operations.spawn(async move {
                    let result = client.poll_chat(&chat, &identity).await;
                    (chat.chat_id, result)
                });
            }
            let Some(finished) = operations.join_next().await else {
                break;
            };
            let (chat_id, result) =
                finished.map_err(|error| PollError::Local(error.to_string()))?;
            match result {
                Ok(()) => ready.push(chat_id),
                Err(error) if error.is_terminal() => return Err(error),
                Err(error @ PollError::Local(_)) => {
                    tracing::warn!(%chat_id, %error, "Skipping Lark chat after poll failure");
                }
                Err(error) if first_error.is_none() => first_error = Some(error),
                Err(_) => (),
            }
        }
        Ok((ready, first_error))
    }

    async fn poll_chat(&self, chat: &Chat, owner: &Identity) -> Result<(), PollError> {
        let now = now();
        let start = self
            .0
            .archive
            .watermark(&chat.chat_id)
            .await?
            .map_or_else(
                || now.saturating_sub((self.0.config.lookback_hours * 3600) as i64),
                |watermark| watermark.saturating_sub(self.0.config.overlap_secs as i64),
            )
            .max(0);
        let start = minute_floor(start);
        let gate = self.chat_gate(&chat.chat_id);
        let guard = gate.lock().await;
        let page = self.recent(chat, start, owner).await?;
        let watermark = page
            .last_parent_ts
            .map(|time| time.min(now))
            .or_else(|| (!page.has_more).then_some(now));
        let inserted = {
            // A concurrent owner tool can be sending an unprefixed reply from another process.
            let _send = self.reply_lock().await?;
            self.ingest(chat, &page.messages, watermark).await?
        };
        drop(guard);
        if self.0.config.download_attachments {
            self.download(&page.messages).await?;
        }
        if self.0.config.fetch_docs {
            self.prefetch_docs(&page.messages, &inserted).await?;
        }
        if page.has_more {
            return Err(CliError::transient("飞书消息超过单次拉取上限，将继续补拉。").into());
        }
        Ok(())
    }

    async fn recent(
        &self,
        chat: &Chat,
        start: i64,
        owner: &Identity,
    ) -> Result<crate::MessagePage, CliError> {
        let mut page_limit = PAGE_LIMIT;
        loop {
            let page = self
                .0
                .cli
                .list_messages(chat, start, page_limit, owner)
                .await?;
            if !page.has_more || page_limit == MAX_PAGE_LIMIT {
                return Ok(page);
            }
            page_limit *= 2;
        }
    }

    async fn ingest(
        &self,
        chat: &Chat,
        messages: &[Message],
        watermark: Option<i64>,
    ) -> Result<Vec<Message>, ArchiveError> {
        let inserted = self
            .0
            .archive
            .ingest(chat.clone(), messages.to_vec(), watermark)
            .await?;
        if !inserted.is_empty() {
            let observer = self
                .0
                .observer
                .lock()
                .expect("observer lock")
                .as_ref()
                .and_then(Weak::upgrade);
            if let Some(observer) = observer {
                observer.on_messages_archived(inserted.len());
            }
        }
        Ok(inserted)
    }

    async fn download(&self, messages: &[Message]) -> Result<(), PollError> {
        for message in messages {
            for resource in resources(&message.content, &message.msg_type) {
                let id = &message.message_id;
                if self.0.archive.attachment_known(id, &resource).await? {
                    continue;
                }
                match self
                    .0
                    .cli
                    .download_resource(id, resource.key, resource.kind, resource.name)
                    .await
                {
                    Ok(download) => self.0.archive.record_attachment(download).await?,
                    Err(error) if error.terminal() => return Err(error.into()),
                    Err(error @ CliError::Other(_)) => {
                        self.0
                            .archive
                            .record_attachment_error(id, &resource, error.to_string())
                            .await?;
                    }
                    Err(error) => {
                        tracing::warn!(%error, message_id = %id, "Lark attachment download will retry on overlap");
                    }
                }
            }
        }
        Ok(())
    }

    async fn prefetch_docs(
        &self,
        messages: &[Message],
        inserted: &[Message],
    ) -> Result<(), PollError> {
        let inserted_ids: HashSet<_> = inserted.iter().map(|msg| msg.message_id.as_str()).collect();
        let mut urls = Vec::new();
        let mut references = HashMap::new();
        for message in messages.iter().rev() {
            let message_is_new = inserted_ids.contains(message.message_id.as_str());
            for link in document_links(&message.content)
                .into_iter()
                .filter(DocumentLink::is_fetchable)
            {
                let (is_new, latest_create_ts) =
                    references.entry(link.url).or_insert_with_key(|url| {
                        urls.push(url.clone());
                        (false, message.create_ts)
                    });
                *is_new |= message_is_new;
                *latest_create_ts = (*latest_create_ts).max(message.create_ts);
            }
        }

        let mut remaining = MAX_PREFETCH_DOCS_PER_POLL;
        for url in urls {
            if remaining == 0 {
                break;
            }
            let (is_new, latest_create_ts) = references[&url];
            if self
                .skip_doc_prefetch(&url, is_new, latest_create_ts)
                .await?
            {
                continue;
            }
            let _gate = self.0.docs.lock().await;
            if self
                .skip_doc_prefetch(&url, is_new, latest_create_ts)
                .await?
            {
                continue;
            }
            remaining -= 1;
            match self.0.cli.fetch_doc(&url).await {
                Ok(doc) => {
                    self.0.archive.cache_doc(doc).await?;
                    self.clear_doc_failure(&url);
                }
                Err(CliError::CliMissing) => return Err(PollError::CliMissing),
                Err(CliError::Unauthorized(reason)) => {
                    self.verify_identity().await?;
                    tracing::warn!(%reason, "Lark document prefetch access denied");
                    self.record_doc_failure(url);
                }
                Err(CliError::Other(reason)) => {
                    tracing::debug!(%reason, "Lark document prefetch failed");
                    self.record_doc_failure(url);
                }
                Err(CliError::Transient { message, .. }) => {
                    tracing::warn!(%message, "Lark document prefetch will retry on overlap");
                }
            }
        }
        Ok(())
    }

    async fn skip_doc_prefetch(
        &self,
        url: &str,
        is_new: bool,
        latest_create_ts: i64,
    ) -> Result<bool, ArchiveError> {
        if self
            .0
            .failed_docs
            .lock()
            .expect("failed docs lock")
            .get(url)
            .is_some_and(|failed_at| failed_at.elapsed() < self.doc_failure_cooldown())
        {
            return Ok(true);
        }
        Ok(self.0.archive.cached_doc(url).await?.is_some_and(|doc| {
            let age = now().saturating_sub(doc.fetched_at);
            age < self.0.config.doc_cache_ttl_secs as i64
                || (!is_new
                    && (doc.fetched_at >= latest_create_ts
                        || age <= self.0.config.overlap_secs as i64))
        }))
    }

    fn doc_failure_cooldown(&self) -> Duration {
        Duration::from_secs(self.0.config.doc_cache_ttl_secs.max(300))
    }

    fn record_doc_failure(&self, url: String) {
        let mut failures = self.0.failed_docs.lock().expect("failed docs lock");
        let failed_at = Instant::now();
        let cooldown = self.doc_failure_cooldown();
        failures.retain(|_, time| failed_at.duration_since(*time) < cooldown);
        if failures.len() >= MAX_FAILED_DOCS
            && let Some((oldest, _)) = failures.iter().min_by_key(|(_, time)| **time)
        {
            let oldest = oldest.clone();
            failures.remove(&oldest);
        }
        failures.insert(url, failed_at);
    }

    fn clear_doc_failure(&self, url: &str) {
        self.0
            .failed_docs
            .lock()
            .expect("failed docs lock")
            .remove(url);
    }

    /// Return a fresh cached document, or read and cache it using the current CLI user.
    ///
    /// An explicit read can retry a document that failed during polling.
    pub async fn fetch_or_cached_doc(&self, url: &str) -> Result<CachedDoc, PollError> {
        if !self.0.config.fetch_docs || !document_link(url).is_some_and(|doc| doc.is_fetchable()) {
            return Err(PollError::Local(
                "飞书文档读取已停用或链接类型不受支持。".into(),
            ));
        }
        let _gate = self.0.docs.lock().await;
        if let Some(doc) = self.0.archive.cached_doc(url).await?
            && now().saturating_sub(doc.fetched_at) < self.0.config.doc_cache_ttl_secs as i64
        {
            self.clear_doc_failure(url);
            return Ok(doc);
        }
        self.verify_identity().await?;
        let doc = self.0.cli.fetch_doc(url).await?;
        self.0.archive.cache_doc(doc.clone()).await?;
        self.clear_doc_failure(url);
        Ok(doc)
    }

    /// Refresh the chat and determine whether a reply may still be sent.
    pub async fn pre_send_check(
        &self,
        item: &ActionableMessage,
        automatic: bool,
    ) -> Result<PreSendDecision, PollError> {
        let mode = if automatic {
            SendMode::Auto
        } else {
            SendMode::Manual { allow_done: false }
        };
        let gate = self.chat_gate(&item.message.chat_id);
        let mut check = gate.lock().await;
        let _send = self.reply_lock().await?;
        self.check(item, mode, &mut check).await
    }

    async fn check(
        &self,
        item: &ActionableMessage,
        mode: SendMode,
        check: &mut PreSendCheck,
    ) -> Result<PreSendDecision, PollError> {
        let message = &item.message;
        let archive = self.archive();
        if !message.is_peer()
            || message.create_ts <= 0
            || (mode == SendMode::Auto && !self.config().allows_auto_reply(message))
        {
            return Ok(PreSendDecision::PolicyBlocked);
        }
        let identity = self.verify_identity().await?;
        let start = minute_floor(message.create_ts.saturating_sub(PRE_SEND_OVERLAP).max(0));
        if check.refreshed_at.is_none_or(|updated| {
            updated.elapsed() >= Duration::from_secs(self.0.config.pre_send_min_interval_secs)
        }) || check.start > start
        {
            check.refreshed_at = None;
            let chat = message.chat();
            let page = self.recent(&chat, start, &identity).await?;
            self.ingest(&chat, &page.messages, None).await?;
            if page.has_more {
                return Err(CliError::transient("发前复核未拉取完整的会话消息。").into());
            }
            check.refreshed_at = Some(Instant::now());
            check.start = start;
        }
        if archive
            .action(&message.message_id)
            .await?
            .is_some_and(|action| {
                action.is_replied()
                    || match mode {
                        SendMode::Auto => {
                            matches!(action.status, ActionStatus::Done | ActionStatus::Silent)
                        }
                        SendMode::Manual { allow_done } => {
                            action.status == ActionStatus::Done && !allow_done
                        }
                    }
            })
        {
            return Ok(PreSendDecision::AlreadyHandled);
        }
        if archive
            .peer_spoke_after(&message.chat_id, &message.message_id)
            .await?
        {
            return Ok(PreSendDecision::PeerSentNewMessage);
        }
        if mode == SendMode::Auto
            && archive
                .recent_auto_reply_count(&message.chat_id, QUOTA_WINDOW)
                .await?
                >= self.config().max_auto_replies_per_chat_6h
        {
            return Ok(PreSendDecision::QuotaExceeded);
        }
        Ok(PreSendDecision::Proceed)
    }

    /// Recheck and send an automatic reply, recording the exact body and returned message ID.
    pub async fn send_auto_reply(
        &self,
        item: &ActionableMessage,
        text: &str,
        assessment: Assessment,
    ) -> Result<ReplyOutcome, PollError> {
        let final_text = self.config().prefixed(text);
        self.send(item, &final_text, assessment, SendMode::Auto)
            .await
    }

    /// Recheck and send the exact owner-approved text, recording the returned message ID.
    pub async fn send_manual_reply(
        &self,
        item: &ActionableMessage,
        approved_text: &str,
    ) -> Result<ReplyOutcome, PollError> {
        self.send(
            item,
            approved_text,
            manual_assessment(),
            SendMode::Manual { allow_done: false },
        )
        .await
    }

    /// Recheck and send an owner-approved reply to an unreplied message that was
    /// already marked done when the owner authorization request began.
    pub async fn send_manual_followup(
        &self,
        item: &ActionableMessage,
        approved_text: &str,
    ) -> Result<ReplyOutcome, PollError> {
        self.send(
            item,
            approved_text,
            manual_assessment(),
            SendMode::Manual { allow_done: true },
        )
        .await
    }

    async fn send(
        &self,
        item: &ActionableMessage,
        text: &str,
        assessment: Assessment,
        mode: SendMode,
    ) -> Result<ReplyOutcome, PollError> {
        let id = &item.message.message_id;
        let automatic = mode == SendMode::Auto;
        let gate = self.chat_gate(&item.message.chat_id);
        let mut check = gate.lock().await;
        // Desktop and terminal owner tools can use the same archive from different processes.
        let _send = self.reply_lock().await?;
        let result = async {
            let decision = self.check(item, mode, &mut check).await?;
            if decision != PreSendDecision::Proceed {
                return Ok(ReplyOutcome::Blocked(decision));
            }
            let sent = self.0.cli.reply_message(id, text, &reply_key(id)).await?;
            Ok(ReplyOutcome::Sent(sent))
        }
        .await;
        match result {
            Ok(ReplyOutcome::Sent(sent)) => {
                check.refreshed_at = None;
                self.archive()
                    .record_reply(id, assessment, text.to_owned(), sent.clone(), automatic)
                    .await?;
                Ok(ReplyOutcome::Sent(sent))
            }
            Err(error) => {
                let error: PollError = error;
                check.refreshed_at = None;
                self.archive()
                    .record_failure(
                        id,
                        assessment,
                        text.to_owned(),
                        error.to_string(),
                        automatic,
                        matches!(error, PollError::Transient { .. }),
                    )
                    .await?;
                Err(error)
            }
            blocked => blocked,
        }
    }

    async fn reply_lock(&self) -> Result<File, PollError> {
        let error = |error: std::io::Error| PollError::Local(format!("飞书回复锁：{error}"));
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options
            .open(self.config().data_dir.join("reply.lock"))
            .map_err(error)?;
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(lock),
                Err(TryLockError::WouldBlock) => time::sleep(Duration::from_millis(25)).await,
                Err(TryLockError::Error(cause)) => return Err(error(cause)),
            }
        }
    }

    fn chat_gate(&self, chat_id: &str) -> Arc<AsyncMutex<PreSendCheck>> {
        self.0
            .chats
            .lock()
            .expect("chat gate lock")
            .entry(chat_id.to_owned())
            .or_default()
            .clone()
    }
}

fn manual_assessment() -> Assessment {
    Assessment {
        category: "manual".into(),
        reason: "owner_approved".into(),
        ..Assessment::default()
    }
}

fn minute_floor(timestamp: i64) -> i64 {
    timestamp.div_euclid(60) * 60
}

/// Derive the stable idempotency key used for every reply to a Lark message.
pub fn reply_key(message_id: &str) -> String {
    let key = Sha256::digest(format!("cortana-lark-reply:{message_id}"));
    key[..16].iter().map(|byte| format!("{byte:02x}")).collect()
}
