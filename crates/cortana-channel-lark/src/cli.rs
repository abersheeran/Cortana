use std::{
    ffi::OsStr,
    fmt, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use chrono::{DateTime, FixedOffset, NaiveDateTime, SecondsFormat, TimeZone};
use serde_json::Value;
use tokio::{process::Command, time};

use crate::{
    Attachment, CachedDoc, Chat, Identity, LarkConfig, Message, now,
    resources::{DocumentLink, DownloadDir, Resource, document_link, private_data_dir},
};

/// A failed call to the local Lark CLI.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CliError {
    /// The executable could not be found.
    CliMissing,
    /// Login or user scopes are missing.
    Unauthorized(String),
    /// A temporary CLI, network, timeout, or rate-limit failure.
    Transient {
        /// Short diagnostic.
        message: String,
        /// Suggested time to wait before the next attempt.
        retry_after: Option<Duration>,
    },
    /// Other CLI, validation, or local filesystem failure.
    Other(String),
}

impl CliError {
    pub(crate) fn transient(message: impl Into<String>) -> Self {
        Self::Transient {
            message: message.into(),
            retry_after: None,
        }
    }

    pub(crate) fn terminal(&self) -> bool {
        matches!(self, Self::CliMissing | Self::Unauthorized(_))
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CliMissing => f.write_str("找不到 lark-cli，请安装或检查 lark.command。"),
            Self::Unauthorized(reason) => write!(
                f,
                "飞书用户身份不可用，请检查 lark-cli 登录状态及权限。{reason}"
            ),
            Self::Transient { message, .. } | Self::Other(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CliError {}

/// The messages returned for one invocation, flattened and ordered by timestamp.
#[derive(Debug)]
pub struct MessagePage {
    /// Parent messages and their thread replies, in stable chronological order.
    pub messages: Vec<Message>,
    /// Whether the bounded invocation has more pages beyond those returned.
    pub has_more: bool,
    pub(crate) last_parent_ts: Option<i64>,
}

/// Runs the local CLI with resolved settings. Every data operation uses the user identity.
#[derive(Clone)]
pub struct LarkCli {
    config: LarkConfig,
}

impl LarkCli {
    /// Create a CLI runner without starting a subprocess.
    pub fn new(config: LarkConfig) -> Self {
        Self { config }
    }

    /// Resolve the local user, falling back to the auth status envelope.
    pub async fn whoami(&self) -> Result<Identity, CliError> {
        let mut reason = String::new();
        match self.run(&["whoami", "--as", "user"], None).await {
            Ok(output) => {
                if let Some(identity) = identity(&output) {
                    return Ok(identity);
                }
                reason = unavailable_reason(&output);
            }
            Err(CliError::Other(_)) => {}
            Err(error) => return Err(error),
        }
        let output = self.run(&["auth", "status", "--json"], None).await?;
        identity(&output).ok_or_else(|| {
            let detail = unavailable_reason(&output);
            CliError::Unauthorized(if detail.is_empty() { reason } else { detail })
        })
    }

    /// Discover active chats in CLI order, excluding ignored and non-normal chats.
    pub async fn list_chats(&self) -> Result<Vec<Chat>, CliError> {
        let output = self
            .run(
                &[
                    "im",
                    "+chat-list",
                    "--as",
                    "user",
                    "--types",
                    "p2p,group",
                    "--sort",
                    "active_time",
                    "--page-size",
                    "100",
                    "--page-all",
                    "--page-limit",
                    "5",
                    "--format",
                    "json",
                ],
                None,
            )
            .await?;
        let chats = array(data(&output), "chats")?;
        let mut seen = std::collections::HashSet::new();
        Ok(chats
            .iter()
            .filter_map(|chat| {
                let id = string(chat, "chat_id");
                if id.is_empty()
                    || !matches!(
                        chat.get("chat_status"),
                        None | Some(Value::Null) | Some(Value::String(_))
                    )
                    || !matches!(string(chat, "chat_status"), "" | "normal")
                    || self.config.ignore_chat_ids.contains(id)
                    || !seen.insert(id)
                {
                    return None;
                }
                let mode = string(chat, "chat_mode");
                Some(Chat {
                    chat_id: id.to_owned(),
                    name: string(chat, "name").to_owned(),
                    mode: if mode.is_empty() {
                        if string(chat, "p2p_target_id").is_empty() {
                            "group"
                        } else {
                            "p2p"
                        }
                    } else {
                        mode
                    }
                    .to_owned(),
                })
            })
            .take(self.config.max_chats)
            .collect())
    }

    /// Fetch a bounded ascending page sequence starting at a Unix timestamp.
    pub async fn list_messages(
        &self,
        chat: &Chat,
        start: i64,
        page_limit: usize,
        owner: &Identity,
    ) -> Result<MessagePage, CliError> {
        let start = FixedOffset::east_opt(self.config.timezone_offset_secs)
            .and_then(|offset| offset.timestamp_opt(start, 0).single())
            .ok_or_else(|| CliError::Other("Invalid Lark polling timestamp or offset".into()))?
            .to_rfc3339_opts(SecondsFormat::Secs, false);
        let output = self
            .run(
                &[
                    "im",
                    "+chat-messages-list",
                    "--as",
                    "user",
                    "--chat-id",
                    &chat.chat_id,
                    "--start",
                    &start,
                    "--order",
                    "asc",
                    "--page-size",
                    "50",
                    "--page-all",
                    "--page-limit",
                    &page_limit.to_string(),
                    "--no-reactions",
                    "--format",
                    "json",
                ],
                None,
            )
            .await?;
        let data = data(&output);
        let mut messages = Vec::new();
        let mut last_parent_ts = None;
        let normalize = |item: &Value, thread| self.normalize(item, chat, owner, thread);
        for item in array(data, "messages")? {
            if let Some(message) = normalize(item, None) {
                if message.create_ts > 0 {
                    last_parent_ts = Some(
                        last_parent_ts
                            .map_or(message.create_ts, |last: i64| last.max(message.create_ts)),
                    );
                }
                messages.push(message);
            }
            let thread = item.get("thread_id").and_then(Value::as_str);
            if let Some(replies) = item.get("thread_replies").and_then(Value::as_array) {
                messages.extend(replies.iter().filter_map(|reply| normalize(reply, thread)));
            }
        }
        messages.sort_by_key(|message| message.create_ts);
        Ok(MessagePage {
            messages,
            last_parent_ts,
            has_more: data
                .get("has_more")
                .and_then(Value::as_bool)
                .unwrap_or_default()
                || output
                    .get("has_more")
                    .and_then(Value::as_bool)
                    .unwrap_or_default(),
        })
    }

    /// Reply to one message with a bounded idempotency key and return the sent message ID.
    pub async fn reply_message(
        &self,
        message_id: &str,
        text: &str,
        idempotency_key: &str,
    ) -> Result<String, CliError> {
        let key = &idempotency_key[..idempotency_key
            .char_indices()
            .nth(50)
            .map_or(idempotency_key.len(), |x| x.0)];
        let content = serde_json::json!({ "text": text }).to_string();
        let output = self
            .run(
                &[
                    "im",
                    "+messages-reply",
                    "--as",
                    "user",
                    "--message-id",
                    message_id,
                    "--msg-type",
                    "text",
                    "--content",
                    &content,
                    "--idempotency-key",
                    key,
                    "--format",
                    "json",
                ],
                None,
            )
            .await?;
        let id = string(data(&output), "message_id");
        if id.is_empty() {
            return Err(CliError::transient(
                "lark-cli did not return a sent message ID",
            ));
        }
        Ok(id.to_owned())
    }

    /// Download a resource to a private file in the configured attachments directory.
    pub async fn download_resource(
        &self,
        message_id: &str,
        key: &str,
        kind: &str,
        name: &str,
    ) -> Result<Attachment, CliError> {
        let kind = match kind {
            "file" => "file",
            "image" => "image",
            _ => return Err(CliError::Other("Unsupported Lark resource type".into())),
        };
        private_data_dir(&self.config.data_dir).map_err(local)?;
        let root = self.config.data_dir.join("attachments");
        let temporary = DownloadDir::new(&root).map_err(local)?;
        let output = temporary.output();
        self.run(
            &[
                OsStr::new("im"),
                "+messages-resources-download".as_ref(),
                "--as".as_ref(),
                "user".as_ref(),
                "--message-id".as_ref(),
                message_id.as_ref(),
                "--file-key".as_ref(),
                key.as_ref(),
                "--type".as_ref(),
                kind.as_ref(),
                "--output".as_ref(),
                output.as_os_str(),
                "--format".as_ref(),
                "json".as_ref(),
            ],
            Some(&root),
        )
        .await?;
        let (path, bytes) = temporary
            .save(
                message_id,
                &Resource { key, kind, name },
                self.config.max_attachment_bytes,
            )
            .map_err(local)?;
        Ok(Attachment {
            message_id: message_id.to_owned(),
            kind: kind.to_owned(),
            key: key.to_owned(),
            name: name.to_owned(),
            path,
            bytes,
        })
    }

    /// Read a supported Lark document in Markdown.
    pub async fn fetch_doc(&self, url: &str) -> Result<CachedDoc, CliError> {
        let Some(DocumentLink { doc_type, .. }) =
            document_link(url).filter(DocumentLink::is_fetchable)
        else {
            return Err(CliError::Other(
                "只支持飞书 docx、wiki 和 docs 文档链接。".into(),
            ));
        };
        if !self.config.fetch_docs {
            return Err(CliError::Other("飞书文档读取已停用。".into()));
        }
        let output = self
            .run(
                &[
                    "docs",
                    "+fetch",
                    "--as",
                    "user",
                    "--doc",
                    url,
                    "--doc-format",
                    "markdown",
                    "--detail",
                    "simple",
                    "--format",
                    "json",
                ],
                None,
            )
            .await?;
        let doc = &data(&output)["document"];
        let text = doc
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| CliError::transient("lark-cli did not return document content"))?;
        let title = doc
            .get("title")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .or_else(|| {
                text.lines()
                    .find_map(|line| line.strip_prefix("# ").map(str::trim))
            })
            .or_else(|| {
                text.split_once("<title>")
                    .and_then(|(_, tail)| tail.split_once("</title>"))
                    .map(|(title, _)| title.trim())
            })
            .unwrap_or_default();
        Ok(CachedDoc {
            url: url.to_owned(),
            doc_type,
            title: title.chars().take(500).collect(),
            text: text.chars().take(60_000).collect(),
            fetched_at: now(),
        })
    }

    fn normalize(
        &self,
        item: &Value,
        chat: &Chat,
        owner: &Identity,
        thread: Option<&str>,
    ) -> Option<Message> {
        let message_id = string(item, "message_id");
        if message_id.is_empty() {
            return None;
        }
        let sender = &item["sender"];
        let sender_id = string(sender, "id");
        let name = string(sender, "name");
        let timestamp = &item["create_time"];
        let content = match &item["content"] {
            Value::String(text) => text.clone(),
            Value::Null => String::new(),
            object => object.to_string(),
        };
        let is_me = !owner.open_id.is_empty() && sender_id == owner.open_id;
        let marker = self.config.identity_prefix.trim();
        let at_me = !owner.open_id.is_empty()
            && owner.open_id != "@_all"
            && item
                .get("mentions")
                .and_then(Value::as_array)
                .is_some_and(|mentions| {
                    mentions.iter().any(|mention| {
                        string(mention, "key") != "@_all" && string(mention, "id") == owner.open_id
                    })
                });
        let optional = |field| {
            item.get(field)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        };
        Some(Message {
            id: 0,
            message_id: message_id.to_owned(),
            chat_id: chat.chat_id.clone(),
            chat_name: chat.name.clone(),
            chat_mode: chat.mode.clone(),
            sender_id: sender_id.to_owned(),
            sender_name: if name.is_empty() { sender_id } else { name }.to_owned(),
            sender_type: string(sender, "sender_type").to_owned(),
            msg_type: string(item, "msg_type").to_owned(),
            is_me,
            is_bot: is_me && !marker.is_empty() && content.trim_start().starts_with(marker),
            at_me,
            content,
            raw_json: item.to_string(),
            create_time: match timestamp {
                Value::String(text) => text.clone(),
                Value::Number(value) => value.to_string(),
                _ => String::new(),
            },
            create_ts: parse_timestamp(timestamp, self.config.timezone_offset_secs)
                .unwrap_or_default(),
            reply_to_id: optional("reply_to_id")
                .or_else(|| optional("reply_to"))
                .map(str::to_owned),
            thread_id: optional("thread_id").or(thread).map(str::to_owned),
            app_link: string(item, "message_app_link").to_owned(),
            inserted_at: now(),
        })
    }

    async fn run(&self, args: &[impl AsRef<OsStr>], cwd: Option<&Path>) -> Result<Value, CliError> {
        let path = &self.config.command;
        // Command resolution for a path containing separators is relative to the host,
        // independently of the resource download directory.
        let program = if cwd.is_some()
            && path.is_relative()
            && path.as_os_str().as_encoded_bytes().contains(&b'/')
        {
            std::env::current_dir().map_err(local)?.join(path)
        } else {
            PathBuf::from(path)
        };
        let mut command = Command::new(program);
        command
            .args(args)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .env("LARKSUITE_CLI_NO_UPDATE_NOTIFIER", "1")
            .env("LARKSUITE_CLI_NO_SKILLS_NOTIFIER", "1");
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        let output = time::timeout(
            Duration::from_secs(self.config.cli_timeout_secs),
            command.output(),
        )
        .await
        .map_err(|_| CliError::transient("lark-cli 调用超时。"))?
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                CliError::CliMissing
            } else {
                local(error)
            }
        })?;
        let body = serde_json::from_slice::<Value>(&output.stdout);
        if !output.status.success() || body.as_ref().is_ok_and(failed) {
            let envelope = json_from_diagnostic(&output.stderr)
                .filter(|value| failed(value) || value.get("error").is_some());
            return Err(classify(
                output.status.code(),
                envelope.as_ref().or_else(|| body.as_ref().ok()),
            ));
        }
        let body = body.map_err(|_| CliError::transient("lark-cli 返回了无效 JSON。"))?;
        if !body.is_object() {
            return Err(CliError::transient("lark-cli 返回了无效 JSON 信封。"));
        }
        Ok(body)
    }
}

fn data(value: &Value) -> &Value {
    value
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(value)
}

fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a [Value], CliError> {
    match value.get(key) {
        Some(Value::Array(items)) => Ok(items),
        // The Go CLI can serialize an empty slice as null.
        Some(Value::Null) => Ok(&[]),
        _ => Err(CliError::transient(format!(
            "lark-cli response is missing {key}"
        ))),
    }
}

fn identity(value: &Value) -> Option<Identity> {
    let body = data(value);
    let unavailable = |part: &Value| {
        part.get("available") == Some(&Value::Bool(false))
            || matches!(
                string(part, "tokenStatus"),
                "missing" | "expired" | "invalid" | "unauthenticated" | "unauthorized"
            )
            || matches!(
                string(part, "status"),
                "missing" | "expired" | "invalid" | "unauthenticated" | "unauthorized"
            )
    };
    if unavailable(value) || unavailable(body) {
        return None;
    }
    let user = [
        &body["onBehalfOf"],
        &body["user"],
        &body["identities"]["user"],
    ]
    .into_iter()
    .find(|user| !string(user, "openId").is_empty() || !string(user, "open_id").is_empty())?;
    if unavailable(user) {
        return None;
    }
    let choose = |camel, snake| {
        [string(user, camel), string(user, snake)]
            .into_iter()
            .find(|part| !part.is_empty())
            .unwrap_or_default()
            .to_owned()
    };
    Some(Identity {
        open_id: choose("openId", "open_id"),
        name: choose("userName", "name"),
    })
}

fn unavailable_reason(value: &Value) -> String {
    let body = data(value);
    let user = &body["identities"]["user"];
    [
        string(user, "message"),
        string(body, "message"),
        string(body, "note"),
        string(body, "hint"),
        string(user, "hint"),
    ]
    .into_iter()
    .find(|text| !text.is_empty())
    .unwrap_or_default()
    .chars()
    .filter(|c| !c.is_control())
    .take(200)
    .collect()
}

fn failed(value: &Value) -> bool {
    value.get("ok") == Some(&Value::Bool(false))
        || value
            .get("code")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 0)
}

fn json_from_diagnostic(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice(bytes).ok().or_else(|| {
        let start = bytes.iter().position(|&b| b == b'{')?;
        let end = bytes.iter().rposition(|&b| b == b'}')?;
        serde_json::from_slice(bytes.get(start..=end)?).ok()
    })
}

fn classify(exit: Option<i32>, envelope: Option<&Value>) -> CliError {
    let value = envelope.unwrap_or(&Value::Null);
    let error = value.get("error").unwrap_or(value);
    let kind = string(error, "type").to_ascii_lowercase();
    let subtype = string(error, "subtype").to_ascii_lowercase();
    let detail = [
        string(error, "message"),
        string(error, "msg"),
        string(value, "msg"),
    ]
    .into_iter()
    .find(|text| !text.is_empty())
    .unwrap_or_default();
    let diagnostic: String = detail
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect();
    let fallback = || {
        format!(
            "lark-cli 调用失败（退出状态 {}）。",
            exit.unwrap_or_default()
        )
    };
    if matches!(
        kind.as_str(),
        "authentication" | "authorization" | "unauthorized" | "auth"
    ) || subtype.contains("missing_scope")
        || error
            .get("missing_scopes")
            .and_then(Value::as_array)
            .is_some_and(|scopes| !scopes.is_empty())
        || exit == Some(3)
    {
        return CliError::Unauthorized(diagnostic);
    }
    let code = error.get("code").or_else(|| value.get("code"));
    let rate_limited = kind.contains("rate")
        || subtype.contains("rate")
        || code.is_some_and(|code| {
            matches!(code.as_i64(), Some(429 | 99991400))
                || matches!(code.as_str(), Some("429" | "99991400"))
        })
        || exit == Some(7);
    let network = matches!(kind.as_str(), "network" | "timeout" | "internal")
        || subtype.contains("timeout")
        || subtype.contains("network");
    if rate_limited || network || error.get("retryable") == Some(&Value::Bool(true)) {
        let retry_after = error
            .get("retry_after")
            .or_else(|| value.get("retry_after"))
            .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
            .map(Duration::from_secs);
        return CliError::Transient {
            message: if diagnostic.is_empty() {
                fallback()
            } else {
                diagnostic
            },
            retry_after,
        };
    }
    if exit == Some(4) {
        return CliError::Unauthorized(diagnostic);
    }
    CliError::Other(if diagnostic.is_empty() {
        fallback()
    } else {
        diagnostic
    })
}

fn local(error: io::Error) -> CliError {
    CliError::Other(error.to_string())
}

pub(crate) fn parse_timestamp(value: &Value, offset: i32) -> Option<i64> {
    let numeric = value.as_i64().or_else(|| value.as_str()?.parse().ok());
    if let Some(epoch) = numeric {
        return Some(if epoch.unsigned_abs() > 100_000_000_000 {
            epoch / 1000
        } else {
            epoch
        });
    }
    let text = value.as_str()?;
    let iso = text.replacen(' ', "T", 1);
    if let Ok(time) = DateTime::parse_from_rfc3339(&iso) {
        return Some(time.timestamp());
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%dT%H:%M%z"] {
        if let Ok(time) = DateTime::parse_from_str(&iso, format) {
            return Some(time.timestamp());
        }
    }
    let offset = if iso.ends_with('Z') { 0 } else { offset };
    let text = iso.trim_end_matches('Z');
    let naive = ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"]
        .into_iter()
        .find_map(|format| NaiveDateTime::parse_from_str(text, format).ok())?;
    Some(
        FixedOffset::east_opt(offset)?
            .from_local_datetime(&naive)
            .single()?
            .timestamp(),
    )
}
