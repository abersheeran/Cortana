//! Long-polling Telegram transport with per-chat message ordering.
#![warn(missing_docs)]

mod api;
mod markdown;
mod prompts;

use std::{
    collections::{HashMap, HashSet, VecDeque, hash_map::Entry},
    fmt,
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use tokio::{task::JoinSet, time};

use api::{ApiError, Bot, CallbackQuery, Message, User};

pub use prompts::{Asking, Button, Client, Prompt, Reply, escape_html};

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

/// An authorized and addressed text message.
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
    /// Text with bot mentions removed and bot commands normalized.
    pub text: String,
}

/// A cheap-to-clone handle to the chat a handler is serving.
#[derive(Clone)]
pub struct Chat(Arc<ChatState>);

struct ChatState {
    id: i64,
    bot: Bot,
    queue: Mutex<VecDeque<Work>>,
}

impl Chat {
    /// Return the Telegram chat ID.
    pub fn id(&self) -> i64 {
        self.0.id
    }

    /// Send Markdown to this chat as Telegram HTML, splitting long messages at
    /// Telegram's limit. The message is sent without replying to a specific message.
    pub async fn send(&self, text: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(send_text(&self.0.bot, self.id(), None, text).await?)
    }

    /// During a handler call, take the first queued message if it is text and
    /// `accept` matches it. Otherwise leave the queue unchanged.
    /// The predicate runs with the queue locked.
    pub fn next_if(&self, accept: impl FnOnce(&Incoming) -> bool) -> Option<Incoming> {
        let mut queue = self.0.queue.lock().unwrap();
        if !matches!(&queue.front()?.action, Action::Handle(message) if accept(message)) {
            return None;
        }
        let Action::Handle(message) = queue.pop_front().unwrap().action else {
            unreachable!("the accepted queue head is a text message");
        };
        Some(message)
    }
}

/// Application callback. Calls from different chats can run concurrently.
#[async_trait]
pub trait Handler: Send + Sync {
    /// Handle an incoming message and optionally return Markdown to send back.
    /// Use `chat` to take queued text or send extra messages during this call.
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
    let mut chats = HashMap::<i64, Chat>::new();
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
                let chat = &chats[&id];
                let next = chat.0.queue.lock().unwrap().pop_front();
                if let Some(job) = next {
                    workers.spawn(process(chat.clone(), handler.clone(), job));
                } else {
                    chats.remove(&id);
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
                            if let Some(job) = update.message.and_then(|message| {
                                if deliver_text(&client, &message) {
                                    None
                                } else {
                                    let allowed = message.from.as_ref().is_some_and(|from| client.allows(from.id));
                                    classify(message, identity.id, identity.username(), allowed)
                                }
                            }) {
                                match chats.entry(job.chat_id) {
                                    Entry::Occupied(chat) => {
                                        chat.get().0.queue.lock().unwrap().push_back(job);
                                    }
                                    Entry::Vacant(entry) => {
                                        let chat = Chat(Arc::new(ChatState {
                                            id: job.chat_id,
                                            bot: bot.clone(),
                                            queue: Mutex::default(),
                                        }));
                                        entry.insert(chat.clone());
                                        workers.spawn(process(chat, handler.clone(), job));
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
    drop(chats);
    match time::timeout(Duration::from_secs(10), async {
        tokio::try_join!(
            async {
                while let Some(joined) = workers.join_next().await {
                    joined?;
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

fn classify(message: Message, bot_id: i64, bot_name: &str, allowed: bool) -> Option<Work> {
    let User {
        id: user_id,
        username,
    } = message.from?;
    let chat_id = message.chat.id;
    let is_private = message.chat.kind == "private";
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
        let (text, addressed) = normalize(input, bot_name);
        let replied_to_bot = message
            .reply_to_message
            .and_then(|reply| reply.from)
            .is_some_and(|author| author.id == bot_id);
        if !(is_private || addressed || replied_to_bot) {
            return None;
        }
        if message.text.is_some() {
            Action::Handle(Incoming {
                chat_id,
                is_private,
                message_id: message.message_id,
                user_id,
                username,
                text,
            })
        } else {
            Action::Reply("Only text messages are supported for now.".into())
        }
    };
    Some(Work {
        chat_id,
        reply_to: (!is_private).then_some(message.message_id),
        action,
    })
}

fn username_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn normalize(text: &str, bot_name: &str) -> (String, bool) {
    let trimmed = text.trim_start();
    let first = trimmed.split_whitespace().next().unwrap_or_default();
    let command = first.strip_prefix('/').filter(|value| !value.is_empty());
    let mut addressed = command.is_some_and(|value| value.chars().all(username_char));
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
    let bot = &chat.0.bot;
    let reply = match action {
        Action::Reply(text) => Some(text),
        Action::Handle(message) => {
            let typing = async {
                let mut ticks = time::interval(Duration::from_secs(4));
                ticks.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
                loop {
                    ticks.tick().await;
                    if let Err(error) = bot.typing(chat_id).await {
                        tracing::warn!(channel = "telegram", %error, "Telegram typing action failed");
                    }
                }
            };
            tokio::select! {
                biased;
                reply = handler.handle(message, chat.clone()) => reply,
                _ = typing => None,
            }
        }
    };
    if let Some(reply) = reply
        && let Err(error) = send_text(bot, chat_id, reply_to, &reply).await
    {
        tracing::warn!(channel = "telegram", %error, "Telegram reply failed");
    }
    chat_id
}

async fn send_text(
    bot: &Bot,
    chat_id: i64,
    reply_to: Option<i64>,
    text: &str,
) -> Result<(), ApiError> {
    for (part, html) in markdown::split(&markdown::render(text)).iter().enumerate() {
        match bot.send(chat_id, reply_to, html, Some("HTML")).await {
            Err(error) if error.unparsable() => {
                tracing::warn!(
                    channel = "telegram",
                    %error,
                    part,
                    "Telegram could not parse rendered Markdown; resending as plain text"
                );
                bot.send(chat_id, reply_to, &markdown::plain(html), None)
                    .await?;
            }
            result => result?,
        }
    }
    Ok(())
}
