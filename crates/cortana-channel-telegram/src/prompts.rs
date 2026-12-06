use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde::Serialize;
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time,
};

use crate::{
    ApiError, DownloadedFile, Error, Identity, OutboundMedia, PollError, SentMedia, TelegramConfig,
    api::Bot, send_text, username_char,
};

type MessageKey = (i64, i64);

/// A button that sends data back to the application when pressed.
#[derive(Clone, Debug, Serialize)]
pub struct Button {
    /// Label displayed to the user.
    #[serde(rename = "text")]
    pub label: String,
    /// Data returned on a press. Must be 1 to 64 UTF-8 bytes.
    #[serde(rename = "callback_data")]
    pub data: String,
}

/// A single Telegram message that accepts button presses and text replies.
#[derive(Debug)]
pub struct Prompt {
    /// Telegram HTML that fits in one message.
    pub html: String,
    /// Inline keyboard rows, in display order.
    pub buttons: Vec<Vec<Button>>,
}

impl Prompt {
    fn validate(&self) -> Result<(), Error> {
        if self
            .buttons
            .iter()
            .flatten()
            .any(|button| !(1..=64).contains(&button.data.len()))
        {
            return Err("Telegram callback data must be 1 to 64 UTF-8 bytes".into());
        }
        Ok(())
    }
}

/// An authorized answer to a prompt.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    /// A button's callback data.
    Button(String),
    /// The original text of a reply to the prompt's message.
    Text(String),
}

/// Escape literal text for use inside Telegram HTML.
pub fn escape_html(text: &str) -> String {
    let mut escaped = String::new();
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// A cheap-to-clone Bot API client. Clones share the same pending prompts.
#[derive(Clone)]
pub struct Client(Arc<Inner>);

struct Inner {
    bot: Bot,
    allowed_users: RwLock<HashSet<i64>>,
    enforce_allowlist: AtomicBool,
    allowlist_version: watch::Sender<u64>,
    sending: watch::Sender<bool>,
    prompts: Mutex<Prompts>,
}

#[derive(Default)]
struct Prompts {
    closed: bool,
    pending: HashMap<MessageKey, mpsc::UnboundedSender<Reply>>,
    background: JoinSet<()>,
}

impl Client {
    /// Use the given settings and connect directly to any loopback endpoint.
    pub fn new(config: &TelegramConfig) -> Result<Self, Error> {
        Ok(Self(Arc::new(Inner {
            bot: Bot::new(config)?,
            enforce_allowlist: AtomicBool::new(!config.allowed_users.is_empty()),
            allowed_users: RwLock::new(config.allowed_users.clone()),
            allowlist_version: watch::Sender::new(0),
            sending: watch::Sender::new(true),
            prompts: Mutex::default(),
        })))
    }

    /// Confirm the token and read the bot's identity without starting polling.
    pub async fn get_me(&self) -> Result<Identity, PollError> {
        let user = self
            .bot()
            .get_me()
            .await
            .map_err(|error| PollError::from_api(&error, true))?;
        let username = user
            .username
            .filter(|name| {
                !name.is_empty()
                    && name.chars().all(username_char)
                    && !self.bot().exposes_token(name)
            })
            .ok_or(PollError::InvalidIdentity)?;
        Ok(Identity {
            id: user.id,
            username,
        })
    }

    /// Replace the allowlist used by already-running pollers and their clones,
    /// closing any open prompts in chats that are no longer authorized.
    pub fn set_allowed_users(&self, users: HashSet<i64>) {
        {
            *self.0.allowed_users.write().unwrap() = users.clone();
            self.0.enforce_allowlist.store(true, Ordering::SeqCst);
        }
        self.0
            .allowlist_version
            .send_modify(|version| *version = version.wrapping_add(1));
        let removed_keys: Vec<MessageKey> = {
            let mut prompts = self.0.prompts.lock().unwrap();
            let removed: Vec<MessageKey> = prompts
                .pending
                .keys()
                .copied()
                .filter(|(chat_id, _)| {
                    users.is_empty() || (*chat_id > 0 && !users.contains(chat_id))
                })
                .collect();
            for key in &removed {
                prompts.pending.remove(key);
            }
            removed
        };
        if !removed_keys.is_empty()
            && let Ok(runtime) = Handle::try_current()
        {
            for (chat_id, message_id) in removed_keys {
                let bot = self.bot().clone();
                runtime.spawn(async move { bot.remove_keyboard(chat_id, message_id).await });
            }
        }
    }

    /// Whether this client currently enforces a user allowlist.
    pub fn has_allowlist(&self) -> bool {
        self.0.enforce_allowlist.load(Ordering::SeqCst)
    }

    /// Whether the live allowlist currently contains at least one user.
    pub fn has_allowed_users(&self) -> bool {
        !self.0.allowed_users.read().unwrap().is_empty()
    }

    /// Whether `user` is currently in the allowlist.
    pub fn is_allowed(&self, user: i64) -> bool {
        self.allows(user)
    }

    /// Whether `chat_id` is permitted under the live allowlist.
    ///
    /// When the allowlist is enforced and empty, every chat (including group chats)
    /// is denied. When non-empty, private chats require `chat_id` to be listed while
    /// group chats (`chat_id <= 0`) remain permitted for listed members.
    pub fn allows_chat(&self, chat_id: i64) -> bool {
        if !self.has_allowlist() {
            return true;
        }
        let allowed = self.0.allowed_users.read().unwrap();
        if allowed.is_empty() {
            return false;
        }
        chat_id <= 0 || allowed.contains(&chat_id)
    }

    /// Subscribe to live allowlist updates.
    pub fn subscribe_allowlist(&self) -> watch::Receiver<u64> {
        self.0.allowlist_version.subscribe()
    }

    /// Subscribe to outbound sending-state updates.
    pub fn subscribe_sending(&self) -> watch::Receiver<bool> {
        self.0.sending.subscribe()
    }

    /// Whether the client still permits new outbound sends and prompts.
    pub fn is_sending(&self) -> bool {
        *self.0.sending.borrow()
    }

    /// Reject new outbound sends and approvals. In-flight chat handler replies
    /// can still complete during the polling loop's shutdown grace period.
    pub fn stop_sending(&self) {
        self.0.sending.send_replace(false);
    }

    /// Close outstanding prompts and give keyboard removal a bounded grace period.
    pub async fn close_prompts(&self) {
        self.stop_sending();
        let (keys, mut background) = {
            let mut prompts = self.0.prompts.lock().unwrap();
            prompts.closed = true;
            let keys: Vec<_> = prompts.pending.drain().map(|(key, _)| key).collect();
            (keys, std::mem::take(&mut prompts.background))
        };
        for (chat_id, message_id) in keys {
            let bot = self.bot().clone();
            background.spawn(async move { bot.remove_keyboard(chat_id, message_id).await });
        }
        if time::timeout(Duration::from_millis(750), async {
            while background.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            background.shutdown().await;
        }
    }

    /// Send Markdown to a chat as Telegram HTML, splitting long messages at
    /// Telegram's length limit and returning each sent message ID in order.
    pub async fn send(
        &self,
        chat_id: i64,
        text: &str,
        reply_to: Option<i64>,
    ) -> Result<Vec<i64>, Error> {
        if !self.allows_chat(chat_id) {
            return Err("Telegram delivery is no longer authorized for this chat".into());
        }
        let mut sending = self.0.sending.subscribe();
        tokio::select! {
            biased;
            _ = sending.wait_for(|active| !active) => Err("Telegram delivery is unavailable".into()),
            result = send_text(self.bot(), chat_id, reply_to, text) => Ok(result?),
        }
    }

    /// Download a Telegram file without exceeding the supplied byte limit.
    pub async fn download(
        &self,
        file_id: &str,
        max_bytes: usize,
    ) -> Result<DownloadedFile, ApiError> {
        self.bot().download(file_id, max_bytes).await
    }

    /// Upload a media file to a chat while outbound delivery is available.
    pub async fn send_media(
        &self,
        chat_id: i64,
        media: &OutboundMedia,
        reply_to: Option<i64>,
    ) -> Result<SentMedia, ApiError> {
        if !self.allows_chat(chat_id) {
            return Err(ApiError::local(
                "Telegram delivery is no longer authorized for this chat",
            ));
        }
        let mut sending = self.0.sending.subscribe();
        tokio::select! {
            biased;
            _ = sending.wait_for(|active| !active) => Err(ApiError::local("Telegram delivery is unavailable")),
            result = self.bot().send_media(chat_id, reply_to, media) => result,
        }
    }

    /// Set a reaction on a message, or clear the bot's reaction with `None`.
    pub async fn react(
        &self,
        chat_id: i64,
        message_id: i64,
        emoji: Option<&str>,
    ) -> Result<(), Error> {
        Ok(self.bot().set_reaction(chat_id, message_id, emoji).await?)
    }

    /// Send a typing action to a chat.
    pub async fn typing(&self, chat_id: i64) -> Result<(), Error> {
        Ok(self.bot().typing(chat_id).await?)
    }

    /// Send an HTML prompt with an inline keyboard. Pass a clone of this client
    /// to [`run`](crate::run) to receive its replies.
    pub async fn ask(&self, chat_id: i64, prompt: &Prompt) -> Result<Asking, Error> {
        self.ask_with_reply(chat_id, prompt, None).await
    }

    /// Send an inline prompt, optionally quoting the message that triggered it.
    pub async fn ask_with_reply(
        &self,
        chat_id: i64,
        prompt: &Prompt,
        reply_to: Option<i64>,
    ) -> Result<Asking, Error> {
        prompt.validate()?;
        if !self.allows_chat(chat_id) {
            return Err("Telegram approvals are no longer authorized for this chat".into());
        }
        let client = self.clone();
        let html = prompt.html.clone();
        let buttons = prompt.buttons.clone();
        let (answer, asking) = oneshot::channel();
        // If the caller cancels during the send, the task still gets the message ID
        // and drops its Asking, which removes the keyboard.
        {
            let mut prompts = self.0.prompts.lock().unwrap();
            if !*self.0.sending.borrow() || prompts.closed {
                return Err("Telegram approvals are unavailable".into());
            }
            while prompts.background.try_join_next().is_some() {}
            prompts.background.spawn(async move {
                let result = client.open_prompt(chat_id, &html, &buttons, reply_to).await;
                let _ = answer.send(result);
            });
        }
        asking
            .await
            .map_err(|_| "Telegram approval was interrupted")?
    }

    async fn open_prompt(
        &self,
        chat_id: i64,
        html: &str,
        buttons: &[Vec<Button>],
        reply_to: Option<i64>,
    ) -> Result<Asking, Error> {
        if !*self.0.sending.borrow() || !self.allows_chat(chat_id) {
            return Err("Telegram approvals are unavailable".into());
        }
        let message_id = self
            .bot()
            .send_prompt(chat_id, html, buttons, reply_to)
            .await?;
        let key = (chat_id, message_id);
        let (sender, replies) = mpsc::unbounded_channel();
        let closed = {
            let mut prompts = self.0.prompts.lock().unwrap();
            let disallowed = !self.allows_chat(chat_id);
            if !prompts.closed && !disallowed {
                prompts.pending.insert(key, sender);
            }
            prompts.closed || disallowed
        };
        if closed {
            self.bot().remove_keyboard(chat_id, message_id).await;
            return Err("Telegram approvals are unavailable".into());
        }
        Ok(Asking {
            client: self.clone(),
            key,
            replies,
            runtime: Handle::current(),
        })
    }

    pub(super) fn bot(&self) -> &Bot {
        &self.0.bot
    }

    pub(super) fn allows(&self, user: i64) -> bool {
        self.0.allowed_users.read().unwrap().contains(&user)
    }

    pub(super) fn deliver(&self, key: MessageKey, reply: Reply) -> bool {
        self.0
            .prompts
            .lock()
            .unwrap()
            .pending
            .get(&key)
            .is_some_and(|sender| sender.send(reply).is_ok())
    }
}

/// An open prompt. Dropping it stops routing replies and removes its keyboard
/// on a best-effort basis.
pub struct Asking {
    client: Client,
    key: MessageKey,
    replies: mpsc::UnboundedReceiver<Reply>,
    runtime: Handle,
}

impl Asking {
    /// Wait for the next authorized press or text reply, or return `None` at shutdown.
    pub async fn reply(&mut self) -> Option<Reply> {
        self.replies.recv().await
    }

    /// Update the message's HTML and keyboard while continuing to receive replies.
    pub async fn edit(&mut self, prompt: &Prompt) -> Result<(), Error> {
        prompt.validate()?;
        let (chat_id, message_id) = self.key;
        Ok(self
            .client
            .bot()
            .edit_prompt(chat_id, message_id, &prompt.html, &prompt.buttons)
            .await?)
    }

    /// Set the final HTML, remove the keyboard, and stop accepting replies.
    pub async fn close(self, html: &str) -> Result<(), Error> {
        let (chat_id, message_id) = self.key;
        self.client
            .bot()
            .edit_prompt(chat_id, message_id, html, &[])
            .await?;
        self.client
            .0
            .prompts
            .lock()
            .unwrap()
            .pending
            .remove(&self.key);
        Ok(())
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        let mut prompts = self.client.0.prompts.lock().unwrap();
        if prompts.pending.remove(&self.key).is_some() {
            let bot = self.client.bot().clone();
            let (chat_id, message_id) = self.key;
            while prompts.background.try_join_next().is_some() {}
            prompts.background.spawn_on(
                async move {
                    bot.remove_keyboard(chat_id, message_id).await;
                },
                &self.runtime,
            );
        }
    }
}
