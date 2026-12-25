//! User-mode Lark polling, local message archive, and guarded replies.
#![warn(missing_docs)]

mod archive;
mod cli;
mod client;
mod resources;

pub use archive::{ArchiveError, LarkArchive};
pub use cli::{CliError, LarkCli, MessagePage};
pub use client::{
    Handler, LarkClient, PollError, PollStatus, PreSendDecision, ReplyOutcome, reply_key,
};
pub use resources::{DocumentLink, document_links};

use std::{
    collections::HashSet,
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Serialize;

/// Resolved settings supplied by the host. No configuration or credentials are read by this crate.
#[derive(Clone, Debug, PartialEq)]
pub struct LarkConfig {
    /// Lark CLI executable or executable name on PATH.
    pub command: PathBuf,
    /// Directory for the archive database and downloaded attachments.
    pub data_dir: PathBuf,
    /// Offset used to interpret timestamps without an explicit UTC offset.
    pub timezone_offset_secs: i32,
    /// Seconds between fast polls.
    pub poll_interval_secs: u64,
    /// Seconds between full sweeps.
    pub full_poll_interval_secs: u64,
    /// Number of the most active chats to poll on a fast tick.
    pub fast_poll_chats: usize,
    /// Maximum number of chats returned by discovery.
    pub max_chats: usize,
    /// Maximum concurrent chat operations in one polling tick.
    pub poll_concurrency: usize,
    /// Initial history window when a chat has no saved watermark.
    pub lookback_hours: u64,
    /// Overlap applied to a chat's saved watermark.
    pub overlap_secs: u64,
    /// Whether automatic replies are enabled.
    pub auto_reply: bool,
    /// Exact identity prefix for automatic replies.
    pub identity_prefix: String,
    /// Chats excluded from polling.
    pub ignore_chat_ids: HashSet<String>,
    /// Chat IDs or display names excluded from automatic replies.
    pub never_auto_reply_chats: HashSet<String>,
    /// Sender IDs or display names excluded from automatic replies.
    pub never_auto_reply_senders: HashSet<String>,
    /// Maximum automatic replies in one chat within six hours.
    pub max_auto_replies_per_chat_6h: usize,
    /// Minimum confidence for an automatic reply.
    pub min_confidence: f64,
    /// Seconds for which a successful same-chat pre-send refresh may be reused.
    pub pre_send_min_interval_secs: u64,
    /// Whether to download resources referenced in archived messages.
    pub download_attachments: bool,
    /// Maximum accepted attachment size.
    pub max_attachment_bytes: u64,
    /// Whether linked documents may be fetched.
    pub fetch_docs: bool,
    /// How long a cached document remains fresh in seconds.
    pub doc_cache_ttl_secs: u64,
    /// Maximum duration of an individual CLI invocation in seconds.
    pub cli_timeout_secs: u64,
}

impl Default for LarkConfig {
    fn default() -> Self {
        Self {
            command: "lark-cli".into(),
            data_dir: "lark".into(),
            timezone_offset_secs: 0,
            poll_interval_secs: 30,
            full_poll_interval_secs: 180,
            fast_poll_chats: 15,
            max_chats: 60,
            poll_concurrency: 4,
            lookback_hours: 24,
            overlap_secs: 180,
            auto_reply: true,
            identity_prefix: "[Cortana 代答] ".into(),
            ignore_chat_ids: HashSet::new(),
            never_auto_reply_chats: HashSet::new(),
            never_auto_reply_senders: HashSet::new(),
            max_auto_replies_per_chat_6h: 2,
            min_confidence: 0.88,
            pre_send_min_interval_secs: 20,
            download_attachments: true,
            max_attachment_bytes: 10 * 1024 * 1024,
            fetch_docs: true,
            doc_cache_ttl_secs: 3600,
            cli_timeout_secs: 30,
        }
    }
}

impl LarkConfig {
    /// Validate these settings before opening the channel or persisting a host configuration.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.command.as_os_str().is_empty()
            || self.command.as_os_str().as_encoded_bytes().contains(&0)
        {
            return Err("lark.command must be a nonempty executable path");
        }
        if self.timezone_offset_secs.unsigned_abs() > 14 * 3600
            || self.timezone_offset_secs % 60 != 0
        {
            return Err("lark timezone must be a minute offset within ±14:00");
        }
        if self.poll_interval_secs < 10 {
            return Err("lark.poll_interval_secs must be at least 10");
        }
        if self.full_poll_interval_secs < self.poll_interval_secs {
            return Err("lark.full_poll_interval_secs must be at least poll_interval_secs");
        }
        if self.fast_poll_chats == 0 || self.max_chats == 0 {
            return Err("lark.fast_poll_chats and lark.max_chats must be positive");
        }
        if !(1..=16).contains(&self.poll_concurrency) {
            return Err("lark.poll_concurrency must be between 1 and 16");
        }
        if !(1..=i64::MAX as u64 / 3600).contains(&self.lookback_hours) {
            return Err("lark.lookback_hours is out of range");
        }
        if [
            self.overlap_secs,
            self.doc_cache_ttl_secs,
            self.pre_send_min_interval_secs,
        ]
        .into_iter()
        .any(|seconds| seconds > i64::MAX as u64)
        {
            return Err(
                "lark overlap, pre-send interval and cache TTL seconds must fit in a signed integer",
            );
        }
        if !(0.0..=1.0).contains(&self.min_confidence) {
            return Err("lark.min_confidence must be between 0 and 1");
        }
        if self.identity_prefix.trim().is_empty()
            || self.identity_prefix.chars().any(char::is_control)
            || self.identity_prefix.chars().count() > 1500
        {
            return Err(
                "lark.identity_prefix must be nonblank, at most 1500 characters, without control characters",
            );
        }
        if !(1..=i64::MAX as u64).contains(&self.max_attachment_bytes) {
            return Err("lark.max_attachment_bytes is out of range");
        }
        if self.cli_timeout_secs == 0 {
            return Err("lark.cli_timeout_secs must be positive");
        }
        if [
            self.poll_interval_secs,
            self.full_poll_interval_secs,
            self.cli_timeout_secs,
        ]
        .into_iter()
        .any(|seconds| {
            Instant::now()
                .checked_add(Duration::from_secs(seconds))
                .is_none()
        }) {
            return Err("lark poll intervals and CLI timeout exceed the supported duration");
        }
        Ok(())
    }

    /// Check the automatic policy for a particular chat and sender.
    pub fn allows_auto_reply(&self, message: &Message) -> bool {
        self.auto_reply
            && message.is_actionable()
            && !self.ignore_chat_ids.contains(&message.chat_id)
            && !self.never_auto_reply_chats.contains(&message.chat_id)
            && (message.chat_name.is_empty()
                || !self.never_auto_reply_chats.contains(&message.chat_name))
            && !self.never_auto_reply_senders.contains(&message.sender_id)
            && (message.sender_name.is_empty()
                || !self.never_auto_reply_senders.contains(&message.sender_name))
    }

    /// Add the exact configured prefix, normalizing any duplicate leading markers.
    pub fn prefixed(&self, text: &str) -> String {
        let mut body = text.trim();
        let marker = self.identity_prefix.trim();
        if !marker.is_empty() {
            while let Some(rest) = body.strip_prefix(marker) {
                body = rest.trim_start();
            }
        }
        format!("{}{body}", self.identity_prefix)
    }
}

/// The Lark user represented by the local CLI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Identity {
    /// The user's open ID.
    pub open_id: String,
    /// The user's display name.
    pub name: String,
}

/// A chat discovered through the local CLI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Chat {
    /// Chat identifier.
    pub chat_id: String,
    /// Display name.
    pub name: String,
    /// Chat mode, typically `p2p` or `group`.
    pub mode: String,
}

/// A normalized message in the local archive.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Message {
    /// Monotonic archive ID, zero before insertion.
    pub id: i64,
    /// Lark message ID.
    pub message_id: String,
    /// Lark chat ID.
    pub chat_id: String,
    /// Chat display name.
    pub chat_name: String,
    /// Chat mode.
    pub chat_mode: String,
    /// Sender ID.
    pub sender_id: String,
    /// Sender display name.
    pub sender_name: String,
    /// Sender type reported by Lark.
    pub sender_type: String,
    /// Message type reported by Lark.
    pub msg_type: String,
    /// Rendered message body.
    pub content: String,
    /// Original Lark message JSON.
    #[serde(skip)]
    pub raw_json: String,
    /// Original timestamp representation.
    pub create_time: String,
    /// Timestamp in Unix seconds.
    pub create_ts: i64,
    /// Referenced parent message ID.
    pub reply_to_id: Option<String>,
    /// Lark thread ID.
    pub thread_id: Option<String>,
    /// Deep link to the message.
    pub app_link: String,
    /// Whether the message was sent as the logged-in owner.
    pub is_me: bool,
    /// Whether an owner-identity message was sent by Cortana.
    pub is_bot: bool,
    /// Whether it explicitly mentions the owner.
    pub at_me: bool,
    /// Time of first insertion in Unix seconds.
    pub inserted_at: i64,
}

impl Message {
    /// Whether the sender is a human peer of the logged-in owner.
    pub fn is_peer(&self) -> bool {
        !self.is_me
            && !self.is_bot
            && !self.sender_id.is_empty()
            && matches!(self.sender_type.as_str(), "" | "user")
    }

    /// Whether a peer addressed the owner in a direct chat or by explicit mention.
    pub fn is_actionable(&self) -> bool {
        self.is_peer() && self.create_ts != 0 && (self.chat_mode == "p2p" || self.at_me)
    }

    fn chat(&self) -> Chat {
        Chat {
            chat_id: self.chat_id.clone(),
            name: self.chat_name.clone(),
            mode: self.chat_mode.clone(),
        }
    }
}

/// A chat's latest actionable message and its preceding context, including the burst.
#[derive(Clone, Debug)]
pub struct ActionableMessage {
    /// The message to handle.
    pub message: Message,
    /// Chronologically ordered preceding messages.
    pub context: Vec<Message>,
}

/// Processing status for an actionable message.
#[derive(Clone, Copy, Debug, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ActionStatus {
    /// Awaiting handling.
    Pending,
    /// A reply was sent.
    Replied,
    /// Reviewed and left for the owner.
    Silent,
    /// A send or its required refresh failed.
    Failed,
    /// Resolved by the owner or superseded.
    Done,
}

/// Model assessment persisted with a silent, failed, or sent action.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct Assessment {
    /// Message category, when known.
    pub category: String,
    /// Confidence, when known.
    pub confidence: Option<f64>,
    /// Reason for the assessment.
    pub reason: String,
}

/// The current processing record for an archived message.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Action {
    /// The target Lark message ID.
    pub message_id: String,
    /// Chat containing the target.
    pub chat_id: String,
    /// Current status.
    pub status: ActionStatus,
    /// Recorded assessment.
    #[serde(flatten)]
    pub assessment: Assessment,
    /// Exact outgoing body, if a send was attempted.
    pub reply_text: Option<String>,
    /// Lark message ID returned for a successful send.
    pub sent_message_id: Option<String>,
    /// Number of failures, capped by the caller's retry policy.
    pub retry_count: usize,
    /// Most recent send or refresh error.
    pub last_error: Option<String>,
    /// Time of the last action update in Unix seconds.
    pub updated_at: i64,
}

impl Action {
    /// Whether an outbound reply has already been recorded for this message.
    pub fn is_replied(&self) -> bool {
        self.status == ActionStatus::Replied || self.sent_message_id.is_some()
    }
}

/// Optional filters for the archive search.
#[derive(Default, Debug)]
pub struct Search {
    /// Whitespace-separated terms, all of which must match.
    pub query: String,
    /// Exact chat ID filter.
    pub chat_id: Option<String>,
    /// Chat name substring.
    pub chat_name: Option<String>,
    /// Sender ID or display name substring.
    pub sender: Option<String>,
}

/// A downloaded message resource.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Attachment {
    /// ID of the source message.
    pub message_id: String,
    /// Resource type, `image` or `file`.
    pub kind: String,
    /// Lark resource key.
    pub key: String,
    /// Original display name.
    pub name: String,
    /// Private local file path.
    pub path: PathBuf,
    /// Size of the downloaded file.
    pub bytes: u64,
}

/// A successfully cached Lark document.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct CachedDoc {
    /// URL of the linked document.
    pub url: String,
    /// Document type.
    pub doc_type: String,
    /// Title reported by the CLI or extracted from Markdown.
    pub title: String,
    /// Cached Markdown.
    pub text: String,
    /// Fetch time in Unix seconds.
    pub fetched_at: i64,
}

/// A bounded archive view aligned on a target message.
#[derive(Clone, Debug, Serialize)]
pub struct MessageContext {
    /// The message requested.
    pub message: Message,
    /// Chronologically ordered context before the target.
    pub before: Vec<Message>,
    /// Chronologically ordered context after the target.
    pub after: Vec<Message>,
    /// Action for the target, if any.
    pub action: Option<Action>,
    /// Downloaded resources for the target.
    pub attachments: Vec<Attachment>,
    /// Referenced Lark documents, including kinds that cannot be fetched.
    pub documents: Vec<DocumentLink>,
}

/// A consistent range of external observations to consolidate.
#[derive(Debug)]
pub struct DreamSnapshot {
    /// Last included message ID, or the prior cursor for a docs-only batch.
    pub max_id: i64,
    /// Messages in archive insertion order.
    pub messages: Vec<Message>,
    /// Actions on included messages.
    pub actions: Vec<Action>,
    /// Documents fetched since the last successful consolidation.
    pub docs: Vec<CachedDoc>,
    docs_through: i64,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

#[cfg(test)]
mod tests;
