use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use serde::Serialize;
use tokio::{runtime::Handle, sync::mpsc};

use crate::{TelegramConfig, api::Bot, send_text};

type Error = Box<dyn std::error::Error + Send + Sync>;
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
    allowed_users: HashSet<i64>,
    pending: Mutex<HashMap<MessageKey, mpsc::UnboundedSender<Reply>>>,
}

impl Client {
    /// Use the given settings and connect directly to any loopback endpoint.
    pub fn new(config: &TelegramConfig) -> Result<Self, Error> {
        Ok(Self(Arc::new(Inner {
            bot: Bot::new(config)?,
            allowed_users: config.allowed_users.clone(),
            pending: Mutex::default(),
        })))
    }

    /// Send Markdown to a chat as Telegram HTML, splitting long messages at
    /// Telegram's length limit.
    pub async fn send(&self, chat_id: i64, text: &str) -> Result<(), Error> {
        Ok(send_text(self.bot(), chat_id, None, text).await?)
    }

    /// Send an HTML prompt with an inline keyboard. Pass a clone of this client
    /// to [`run`](crate::run) to receive its replies.
    pub async fn ask(&self, chat_id: i64, prompt: &Prompt) -> Result<Asking, Error> {
        prompt.validate()?;
        let client = self.clone();
        let html = prompt.html.clone();
        let buttons = prompt.buttons.clone();
        // If the caller cancels during the send, the task still gets the message ID
        // and drops its Asking, which removes the keyboard.
        Ok(tokio::spawn(async move {
            let message_id = client.bot().send_prompt(chat_id, &html, &buttons).await?;
            let key = (chat_id, message_id);
            let (sender, replies) = mpsc::unbounded_channel();
            client.0.pending.lock().unwrap().insert(key, sender);
            Ok::<_, crate::api::ApiError>(Asking {
                client,
                key,
                replies,
                runtime: Handle::current(),
                closed: false,
            })
        })
        .await??)
    }

    pub(super) fn bot(&self) -> &Bot {
        &self.0.bot
    }

    pub(super) fn allowed_users(&self) -> &HashSet<i64> {
        &self.0.allowed_users
    }

    pub(super) fn deliver(&self, key: MessageKey, reply: Reply) -> bool {
        self.0
            .pending
            .lock()
            .unwrap()
            .get(&key)
            .is_some_and(|sender| sender.send(reply).is_ok())
    }

    fn unregister(&self, key: MessageKey) {
        self.0.pending.lock().unwrap().remove(&key);
    }
}

/// An open prompt. Dropping it stops routing replies and removes its keyboard
/// on a best-effort basis.
pub struct Asking {
    client: Client,
    key: MessageKey,
    replies: mpsc::UnboundedReceiver<Reply>,
    runtime: Handle,
    closed: bool,
}

impl Asking {
    /// Wait for the next authorized press or text reply.
    pub async fn reply(&mut self) -> Reply {
        self.replies
            .recv()
            .await
            .expect("an open prompt keeps its sender")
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
    pub async fn close(mut self, html: &str) -> Result<(), Error> {
        self.client.unregister(self.key);
        let (chat_id, message_id) = self.key;
        self.client
            .bot()
            .edit_prompt(chat_id, message_id, html, &[])
            .await?;
        self.closed = true;
        Ok(())
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        if !self.closed {
            self.client.unregister(self.key);
            let bot = self.client.bot().clone();
            let (chat_id, message_id) = self.key;
            self.runtime.spawn(async move {
                bot.remove_keyboard(chat_id, message_id).await;
            });
        }
    }
}
