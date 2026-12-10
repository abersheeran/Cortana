//! Long-polling Telegram transport with per-chat message ordering.
#![warn(missing_docs)]

mod api;
mod markdown;
mod media;
mod prompts;

use std::{
    collections::{HashMap, HashSet, VecDeque, hash_map::Entry},
    fmt,
    future::Future,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use tokio::{sync::watch, task::JoinSet, time};

use api::{Bot, CallbackQuery, Message, User};

pub use api::ApiError;
pub use media::{
    DownloadedFile, IncomingAttachment, MediaKind, OutboundMedia, SendMediaKind, SentMedia,
};
pub use prompts::{Asking, Button, Client, Prompt, Reply, escape_html};

type Error = Box<dyn std::error::Error + Send + Sync>;

/// The official Telegram Bot API root.
pub const DEFAULT_API_BASE: &str = "https://api.telegram.org";

/// Connection settings and the users who may reach the handler.
pub struct TelegramConfig {
    /// Bot credential issued by BotFather.
    pub token: String,
    /// Bot API root. Defaults to `https://api.telegram.org`.
    ///
    /// The client uses the standard proxy environment variables. Loopback
    /// endpoints (`localhost`, `127.0.0.0/8`, and `::1`) connect directly.
    pub api_base: String,
    /// Allowed Telegram user IDs. An empty set denies everyone.
    pub allowed_users: HashSet<i64>,
    /// How long Telegram should wait for updates in each poll.
    pub poll_timeout: Duration,
}

impl TelegramConfig {
    /// Create settings for Telegram's public Bot API with a 30-second poll.
    pub fn new(token: impl Into<String>, allowed_users: HashSet<i64>) -> Self {
        Self {
            token: token.into(),
            api_base: DEFAULT_API_BASE.into(),
            allowed_users,
            poll_timeout: Duration::from_secs(30),
        }
    }

    /// Check the token syntax without making a network request.
    pub fn validate_token(token: &str) -> Result<(), &'static str> {
        api::validate_token(token)
    }

    /// Validate a Bot API root without making a network request.
    pub fn validate_api_base(base: &str) -> Result<(), &'static str> {
        api::api_base(base).map(|_| ())
    }
}

/// An authorized and addressed message or media group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Incoming {
    /// Chat where the message was sent.
    pub chat_id: i64,
    /// Whether the chat is one-to-one with the bot.
    pub is_private: bool,
    /// Message to reply to in a group.
    pub message_id: i64,
    /// Sender's Telegram user ID.
    pub user_id: i64,
    /// Sender's username, if available.
    pub username: Option<String>,
    /// Text or caption with bot mentions removed and bot commands normalized.
    pub text: String,
    /// Attachments in message order.
    pub attachments: Vec<IncomingAttachment>,
    /// Message quoted by the sender, if Telegram supplied it.
    pub reply_to: Option<Quoted>,
}

/// Information about a message the sender quoted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quoted {
    /// Telegram message ID in this chat.
    pub message_id: i64,
    /// Whether the quoted message was sent by a bot.
    pub from_bot: bool,
    /// Quoted text or media caption, when provided by Telegram.
    pub text: Option<String>,
}

/// A cheap-to-clone handle to the chat a handler is serving.
#[derive(Clone)]
pub struct Chat {
    id: i64,
    sender: Option<i64>,
    client: Client,
}

impl Client {
    /// Address a known chat before an incoming message provides a chat handle.
    pub fn chat(&self, id: i64) -> Chat {
        Chat {
            id,
            sender: None,
            client: self.clone(),
        }
    }

    /// Address a known chat while retaining the original sender's allowlist check.
    pub fn chat_for_sender(&self, id: i64, sender: i64) -> Chat {
        Chat {
            id,
            sender: Some(sender),
            client: self.clone(),
        }
    }
}

impl Chat {
    /// Return the Telegram chat ID.
    pub fn id(&self) -> i64 {
        self.id
    }

    /// The message sender bound to this handle, when known.
    pub fn sender_id(&self) -> Option<i64> {
        self.sender
    }

    /// Return a chat-level handle without binding to a specific message sender.
    pub fn without_sender(&self) -> Self {
        Self {
            id: self.id,
            sender: None,
            client: self.client.clone(),
        }
    }

    /// Return whether this chat/sender is still permitted under the client's live allowlist.
    pub fn is_authorized(&self) -> bool {
        if let Some(sender) = self.sender {
            !self.client.has_allowlist() || self.client.is_allowed(sender)
        } else {
            self.client.allows_chat(self.id)
        }
    }

    /// Return whether outbound sending is still enabled on the underlying client.
    pub fn is_sending(&self) -> bool {
        self.client.is_sending()
    }

    /// Subscribe to live allowlist updates for the underlying client.
    pub fn subscribe_allowlist(&self) -> watch::Receiver<u64> {
        self.client.subscribe_allowlist()
    }

    /// Subscribe to outbound sending-state updates for the underlying client.
    pub fn subscribe_sending(&self) -> watch::Receiver<bool> {
        self.client.subscribe_sending()
    }

    /// Send Markdown to this chat as Telegram HTML, splitting long messages at
    /// Telegram's limit and returning each sent message ID in order.
    pub async fn send(&self, text: &str, reply_to: Option<i64>) -> Result<Vec<i64>, Error> {
        if !self.is_authorized() {
            return Err("Telegram delivery is no longer authorized for this chat".into());
        }
        Ok(send_text(self.client.bot(), self.id, reply_to, text).await?)
    }

    /// Download a Telegram file without exceeding the supplied byte limit.
    pub async fn download(
        &self,
        file_id: &str,
        max_bytes: usize,
    ) -> Result<DownloadedFile, ApiError> {
        if !self.is_authorized() {
            return Err(ApiError::local(
                "Telegram delivery is no longer authorized for this chat",
            ));
        }
        self.client.download(file_id, max_bytes).await
    }

    /// Upload a media file to this chat, optionally quoting an earlier message.
    pub async fn send_media(
        &self,
        media: &OutboundMedia,
        reply_to: Option<i64>,
    ) -> Result<SentMedia, ApiError> {
        if !self.is_authorized() {
            return Err(ApiError::local(
                "Telegram delivery is no longer authorized for this chat",
            ));
        }
        self.client.bot().send_media(self.id, reply_to, media).await
    }

    /// Set or clear the bot's reaction on one message in this chat.
    pub async fn react(&self, message_id: i64, emoji: Option<&str>) -> Result<(), Error> {
        if emoji.is_some() && !self.is_authorized() {
            return Err("Telegram delivery is no longer authorized for this chat".into());
        }
        self.client.react(self.id, message_id, emoji).await
    }

    /// Send a typing action to this chat.
    pub async fn typing(&self) -> Result<(), Error> {
        if !self.is_authorized() {
            return Err("Telegram delivery is no longer authorized for this chat".into());
        }
        self.client.typing(self.id).await
    }

    /// Open an inline prompt in this chat, optionally quoting its trigger.
    pub async fn ask(&self, prompt: &Prompt, reply_to: Option<i64>) -> Result<Asking, Error> {
        if !self.is_authorized() {
            return Err("Telegram delivery is no longer authorized for this chat".into());
        }
        self.client.ask_with_reply(self.id, prompt, reply_to).await
    }
}

/// Application callback. Calls from different chats can run concurrently.
#[async_trait]
pub trait Handler: Send + Sync {
    /// Handle an incoming message and optionally return Markdown to send back.
    /// Use `chat` for reactions, typing, prompts, or extra messages.
    async fn handle(&self, message: Incoming, chat: Chat) -> Option<String>;
}

/// The connection mode determines who handles a sustained polling conflict.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConflictPolicy {
    /// Return the conflict so the hosting process can release the bot.
    Managed,
    /// Keep retrying and warn that another program is polling the same bot.
    Standalone,
}

/// The identity confirmed by the Bot API.
#[derive(Clone)]
pub struct Identity {
    id: i64,
    username: String,
}

impl Identity {
    /// Bot username without the leading @.
    pub fn username(&self) -> &str {
        &self.username
    }
}

/// Polling progress. Error strings omit request URLs, tokens and conversation IDs.
#[derive(Debug, Eq, PartialEq)]
pub enum PollStatus {
    /// Polling can start or has recovered from a temporary failure.
    Connected {
        /// Bot username without the leading @.
        username: String,
    },
    /// Polling will resume after the current delay.
    Retrying {
        /// Short, redacted reason for the delay.
        error: String,
        /// Next attempt in Unix milliseconds.
        retry_at: u64,
    },
}

/// A reason polling or bot identification cannot continue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PollError {
    /// The Bot API did not recognize the bot credential.
    Unauthorized,
    /// A registered webhook prevents polling.
    Webhook,
    /// Another client has repeatedly interrupted this client's polling.
    Conflict,
    /// A temporary error while identifying the bot.
    Unreachable,
    /// The Bot API returned a bot without a usable username.
    InvalidIdentity,
    /// A Bot API request failed with this status code.
    Api(u16),
    /// An update handler or callback worker failed.
    Worker,
}

impl fmt::Display for PollError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized => f.write_str("Telegram rejected the bot token (401 or 404). Check the token in the configuration."),
            Self::Webhook => f.write_str("Telegram polling is blocked by an active webhook (409). Remove the webhook before polling."),
            Self::Conflict => f.write_str("Another program is polling with this Telegram bot token (409). Stop the other poller before retrying."),
            Self::Unreachable => f.write_str("Could not reach the Telegram Bot API. Check the connection and API base URL."),
            Self::InvalidIdentity => f.write_str("Telegram returned no valid bot username."),
            Self::Api(code) => write!(f, "Telegram Bot API request failed ({code})."),
            Self::Worker => f.write_str("A Telegram update worker failed."),
        }
    }
}

impl std::error::Error for PollError {}

impl PollError {
    fn from_api(error: &ApiError, identifying: bool) -> Self {
        match error.code {
            Some(401) => Self::Unauthorized,
            Some(404) if identifying => Self::Unauthorized,
            Some(409) if error.webhook() => Self::Webhook,
            _ if error.transient() => Self::Unreachable,
            Some(code) => Self::Api(code),
            None => Self::Unreachable,
        }
    }
}

/// Identify the bot, then receive and handle updates until shutdown or a terminal error.
/// The observer is awaited before polling starts or resumes.
pub async fn run<F: Future<Output = ()>>(
    client: Client,
    handler: Arc<dyn Handler>,
    policy: ConflictPolicy,
    observe: impl FnMut(PollStatus) -> F,
    shutdown: impl Future<Output = ()>,
) -> Result<(), PollError> {
    tokio::pin!(shutdown);
    let identity = tokio::select! {
        biased;
        _ = &mut shutdown => return Ok(()),
        identity = client.get_me() => identity?,
    };
    run_identified(client, identity, handler, policy, observe, shutdown).await
}

/// Poll with a previously confirmed identity. Clones of the same client share
/// the current allowlist and the pending prompts.
///
/// Shutdown stops polling and may drop queued messages. Active handlers and
/// their replies have up to ten seconds to finish.
pub async fn run_identified<F: Future<Output = ()>>(
    client: Client,
    identity: Identity,
    handler: Arc<dyn Handler>,
    policy: ConflictPolicy,
    mut observe: impl FnMut(PollStatus) -> F,
    shutdown: impl Future<Output = ()>,
) -> Result<(), PollError> {
    let bot = client.bot();
    tokio::pin!(shutdown);
    let connected = || PollStatus::Connected {
        username: identity.username.clone(),
    };
    tokio::select! {
        biased;
        _ = &mut shutdown => return Ok(()),
        _ = observe(connected()) => (),
    }
    let mut offset = 0;
    let mut backoff = 1;
    let mut retrying = false;
    let mut conflicts = Conflicts::default();
    let mut workers = JoinSet::new();
    let mut callbacks = JoinSet::new();
    let mut chats = HashMap::<i64, VecDeque<Work>>::new();
    let mut albums = Albums::default();
    let mut poll = Box::pin(bot.poll(offset, Duration::ZERO));
    let result = loop {
        tokio::select! {
            biased;
            _ = &mut shutdown => break Ok(()),
            Some(joined) = callbacks.join_next() => {
                if joined.is_err() {
                    break Err(PollError::Worker);
                }
            },
            Some(joined) = workers.join_next() => {
                let Ok(id) = joined else {
                    break Err(PollError::Worker);
                };
                advance_chat(&client, &handler, &mut chats, &mut workers, id);
            }
            _ = albums.wait() => {
                for job in albums.ready(false) {
                    enqueue(&client, &handler, &mut chats, &mut workers, job);
                }
            }
            result = &mut poll => {
                let delay = match result {
                    Ok(updates) => {
                        if retrying {
                            tokio::select! {
                                biased;
                                _ = &mut shutdown => break Ok(()),
                                _ = observe(connected()) => (),
                            }
                            retrying = false;
                        }
                        conflicts = Conflicts::default();
                        let mut next_offset = offset;
                        for update in updates.into_iter().filter(|update| update.update_id >= offset) {
                            next_offset = next_offset.max(update.update_id.saturating_add(1));
                            if let Some(query) = update.callback_query {
                                handle_callback(&client, query, &mut callbacks);
                            }
                            if let Some(message) = update.message
                                && !deliver_text(&client, &message)
                            {
                                let allowed = message.from.as_ref().is_some_and(|from| client.allows(from.id));
                                if let Some((job, album, addressed)) = classify(message, identity.id, identity.username(), allowed) {
                                    if let Some(album) = album {
                                        albums.add(album, job, addressed);
                                    } else {
                                        enqueue(&client, &handler, &mut chats, &mut workers, job);
                                    }
                                }
                            }
                        }
                        offset = next_offset;
                        backoff = 1;
                        Duration::ZERO
                    }
                    Err(error) if error.webhook() || !error.transient() => {
                        break Err(PollError::from_api(&error, false));
                    }
                    Err(error) => {
                        let conflict = error.updates_conflict();
                        if conflicts.record(conflict) && policy == ConflictPolicy::Managed {
                            break Err(PollError::Conflict);
                        }
                        let seconds = backoff.max(error.retry_after.unwrap_or(0));
                        let reason = if conflict {
                            "Another program is polling with this Telegram bot token (409).".to_owned()
                        } else {
                            error.to_string()
                        };
                        tracing::warn!(channel = "telegram", error = %reason, seconds, "Telegram polling failed; retrying");
                        backoff = (backoff * 2).min(30);
                        retrying = true;
                        tokio::select! {
                            biased;
                            _ = &mut shutdown => break Ok(()),
                            _ = observe(PollStatus::Retrying {
                                error: reason,
                                retry_at: now().saturating_add(seconds * 1000),
                            }) => (),
                        }
                        Duration::from_secs(seconds)
                    }
                };
                poll.set(bot.poll(offset, delay));
            }
        }
    };
    drop(poll);
    if result.is_err() {
        tokio::join!(workers.shutdown(), callbacks.shutdown());
        return result;
    }
    for queue in chats.values_mut() {
        queue.clear();
    }
    for job in albums.ready(true) {
        enqueue(&client, &handler, &mut chats, &mut workers, job);
    }
    match time::timeout(Duration::from_secs(10), async {
        tokio::try_join!(
            async {
                while let Some(joined) = workers.join_next().await {
                    advance_chat(&client, &handler, &mut chats, &mut workers, joined?);
                }
                Ok(())
            },
            async {
                while let Some(joined) = callbacks.join_next().await {
                    joined?;
                }
                Ok(())
            }
        )?;
        Ok::<_, tokio::task::JoinError>(())
    })
    .await
    {
        Ok(result) => result.map_err(|_| PollError::Worker)?,
        Err(_) => {
            tokio::join!(workers.shutdown(), callbacks.shutdown());
        }
    }
    Ok(())
}

fn enqueue(
    client: &Client,
    handler: &Arc<dyn Handler>,
    chats: &mut HashMap<i64, VecDeque<Work>>,
    workers: &mut JoinSet<i64>,
    job: Work,
) {
    let id = job.chat_id;
    match chats.entry(id) {
        Entry::Occupied(mut entry) => entry.get_mut().push_back(job),
        Entry::Vacant(entry) => {
            entry.insert(VecDeque::new());
            workers.spawn(process(client.chat(id), handler.clone(), job));
        }
    }
}

fn advance_chat(
    client: &Client,
    handler: &Arc<dyn Handler>,
    chats: &mut HashMap<i64, VecDeque<Work>>,
    workers: &mut JoinSet<i64>,
    id: i64,
) {
    if let Some(job) = chats.get_mut(&id).expect("worker chat").pop_front() {
        workers.spawn(process(client.chat(id), handler.clone(), job));
    } else {
        chats.remove(&id);
    }
}

#[derive(Default)]
struct Conflicts {
    first: Option<time::Instant>,
    consecutive: u8,
}

impl Conflicts {
    fn record(&mut self, conflict: bool) -> bool {
        if !conflict {
            self.consecutive = 0;
            return false;
        }
        self.consecutive = self.consecutive.saturating_add(1);
        let first = self.first.get_or_insert_with(time::Instant::now);
        self.consecutive >= 3 || first.elapsed() >= Duration::from_secs(60)
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn handle_callback(client: &Client, query: CallbackQuery, callbacks: &mut JoinSet<()>) {
    let key = query
        .message
        .map(|message| (message.chat.id, message.message_id));
    let (notice, expired) = if !client.allows(query.from.id) {
        (Some("Not authorized."), None)
    } else if key
        .zip(query.data)
        .is_some_and(|(key, data)| client.deliver(key, Reply::Button(data)))
    {
        (None, None)
    } else {
        (Some("This prompt is no longer active."), key)
    };
    let bot = client.bot().clone();
    callbacks.spawn(async move {
        tokio::join!(bot.answer_callback(&query.id, notice), async {
            if let Some((chat_id, message_id)) = expired {
                bot.remove_keyboard(chat_id, message_id).await;
            }
        });
    });
}

fn deliver_text(client: &Client, message: &Message) -> bool {
    let (Some(sender), Some(reply_to), Some(text)) =
        (&message.from, &message.reply_to_message, &message.text)
    else {
        return false;
    };
    client.allows(sender.id)
        && client.deliver(
            (message.chat.id, reply_to.message_id),
            Reply::Text(text.clone()),
        )
}

struct Work {
    chat_id: i64,
    reply_to: Option<i64>,
    action: Action,
}

enum Action {
    Handle(Incoming),
    Reply(String),
}

const ALBUM_IDLE: Duration = Duration::from_millis(600);
const ALBUM_LIMIT: usize = 10;

#[derive(Default)]
struct Albums(Vec<Album>);

struct Album {
    id: String,
    job: Work,
    addressed: bool,
    deadline: time::Instant,
}

impl Albums {
    fn add(&mut self, id: String, job: Work, addressed: bool) {
        let deadline = time::Instant::now() + ALBUM_IDLE;
        let sender = match &job.action {
            Action::Handle(incoming) => Some(incoming.user_id),
            Action::Reply(_) => None,
        };
        if let Some(album) = self.0.iter_mut().find(|album| {
            album.job.chat_id == job.chat_id
                && album.id == id
                && match &album.job.action {
                    Action::Handle(incoming) => Some(incoming.user_id) == sender,
                    Action::Reply(_) => false,
                }
        }) {
            album.deadline = deadline;
            album.addressed |= addressed;
            if let (Action::Handle(first), Action::Handle(next)) =
                (&mut album.job.action, job.action)
            {
                let space = ALBUM_LIMIT.saturating_sub(first.attachments.len());
                if space > 0 {
                    first
                        .attachments
                        .extend(next.attachments.into_iter().take(space));
                }
                if first.reply_to.is_none() {
                    first.reply_to = next.reply_to;
                }
                if !next.text.trim().is_empty() {
                    if !first.text.trim().is_empty() {
                        first.text.push_str("\n\n");
                    }
                    first.text.push_str(&next.text);
                }
            }
        } else {
            self.0.push(Album {
                id,
                job,
                addressed,
                deadline,
            });
        }
    }

    async fn wait(&self) {
        if let Some(deadline) = self.0.iter().map(|album| album.deadline).min() {
            time::sleep_until(deadline).await;
        } else {
            std::future::pending().await
        }
    }

    fn ready(&mut self, flush: bool) -> impl Iterator<Item = Work> + '_ {
        let now = time::Instant::now();
        self.0
            .extract_if(.., move |album| flush || now >= album.deadline)
            .filter(|album| album.addressed)
            .map(|album| album.job)
    }
}

fn classify(
    mut message: Message,
    bot_id: i64,
    bot_name: &str,
    allowed: bool,
) -> Option<(Work, Option<String>, bool)> {
    let attachment = message.take_attachment();
    let User {
        id: user_id,
        username,
        ..
    } = message.from?;
    let chat_id = message.chat.id;
    let is_private = message.chat.kind == "private";
    let mut album = None;
    let mut addressed = is_private;
    let action = if !allowed {
        if !is_private {
            return None;
        }
        Action::Reply(format!(
            "Not authorized. Your Telegram user ID is {user_id}."
        ))
    } else {
        let input = message
            .text
            .as_deref()
            .or(message.caption.as_deref())
            .unwrap_or_default();
        let (text, mentioned) = normalize(
            input,
            bot_name,
            message.text.is_some() && attachment.is_none(),
        );
        let replied_to_bot = message
            .reply_to_message
            .as_ref()
            .and_then(|reply| reply.from.as_ref())
            .is_some_and(|author| author.id == bot_id);
        addressed |= mentioned || replied_to_bot;
        if attachment.is_some() {
            album = message.media_group_id;
        }
        if !addressed && album.is_none() {
            return None;
        }
        if message.text.is_some() || attachment.is_some() {
            Action::Handle(Incoming {
                chat_id,
                is_private,
                message_id: message.message_id,
                user_id,
                username,
                text,
                attachments: attachment.into_iter().collect(),
                reply_to: message.reply_to_message.map(|reply| Quoted {
                    message_id: reply.message_id,
                    from_bot: reply
                        .from
                        .is_some_and(|author| author.is_bot || author.id == bot_id),
                    text: reply.text.or(reply.caption),
                }),
            })
        } else {
            Action::Reply("Unsupported message type. Send text, photos, or files.".into())
        }
    };
    Some((
        Work {
            chat_id,
            reply_to: (!is_private).then_some(message.message_id),
            action,
        },
        album,
        addressed,
    ))
}

fn username_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn normalize(text: &str, bot_name: &str, allow_bare_command: bool) -> (String, bool) {
    let trimmed = text.trim_start();
    let first = trimmed.split_whitespace().next().unwrap_or_default();
    let command = first.strip_prefix('/').filter(|value| !value.is_empty());
    let mut addressed =
        allow_bare_command && command.is_some_and(|value| value.chars().all(username_char));
    let suffix = command
        .and_then(|value| value.split_once('@'))
        .filter(|(name, target)| {
            !name.is_empty()
                && name.chars().all(username_char)
                && target.eq_ignore_ascii_case(bot_name)
        })
        .map(|(name, _)| text.len() - trimmed.len() + name.len() + 1);
    let mut normalized = String::new();
    let mut start = 0;
    for (at, _) in text.match_indices('@') {
        let after = &text[at + 1..];
        let Some((candidate, rest)) = after.get(..bot_name.len()).zip(after.get(bot_name.len()..))
        else {
            continue;
        };
        if !candidate.eq_ignore_ascii_case(bot_name) || rest.starts_with(username_char) {
            continue;
        }
        if suffix != Some(at) && text[..at].ends_with(username_char) {
            continue;
        }
        let before = &text[start..at];
        normalized.push_str(if rest.starts_with(' ') {
            before.strip_suffix(' ').unwrap_or(before)
        } else {
            before
        });
        start = at + 1 + bot_name.len();
        addressed = true;
    }
    if start == 0 {
        return (text.to_owned(), addressed);
    }
    normalized.push_str(&text[start..]);
    (normalized.trim().to_owned(), addressed)
}

async fn process(chat: Chat, handler: Arc<dyn Handler>, job: Work) -> i64 {
    let Work {
        reply_to, action, ..
    } = job;
    let chat_id = chat.id();
    let result = match action {
        Action::Reply(text) => send_text(chat.client.bot(), chat_id, reply_to, &text)
            .await
            .map(|_| ())
            .map_err(Error::from),
        Action::Handle(message) => {
            let chat = chat.client.chat_for_sender(chat.id, message.user_id);
            if !chat.is_authorized() {
                return chat_id;
            }
            match handler.handle(message, chat.clone()).await {
                Some(reply) => chat.send(&reply, reply_to).await.map(|_| ()),
                None => Ok(()),
            }
        }
    };
    if let Err(error) = result {
        tracing::warn!(channel = "telegram", %error, "Telegram reply failed");
    }
    chat_id
}

async fn send_text(
    bot: &Bot,
    chat_id: i64,
    reply_to: Option<i64>,
    text: &str,
) -> Result<Vec<i64>, ApiError> {
    let mut message_ids = Vec::new();
    for (part, html) in markdown::split(&markdown::render(text)).iter().enumerate() {
        let id = match bot.send(chat_id, reply_to, html, Some("HTML")).await {
            Err(error) if error.unparsable() => {
                tracing::warn!(
                    channel = "telegram",
                    %error,
                    part,
                    "Telegram could not parse rendered Markdown; resending as plain text"
                );
                bot.send(chat_id, reply_to, &markdown::plain(html), None)
                    .await?
            }
            result => result?,
        };
        message_ids.push(id);
    }
    Ok(message_ids)
}
