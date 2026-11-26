use std::{fmt, sync::Arc, time::Duration};

use reqwest::{Client, Url};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::time;

use crate::{Button, TelegramConfig};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub(super) struct Bot {
    client: Client,
    base: Url,
    token: Arc<str>,
    poll_timeout: Duration,
}

#[derive(Deserialize)]
struct Envelope<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
    error_code: Option<u16>,
    parameters: Option<Parameters>,
}

#[derive(Deserialize)]
struct Parameters {
    retry_after: Option<u64>,
}

#[derive(Deserialize)]
pub(super) struct User {
    pub id: i64,
    pub username: Option<String>,
    #[serde(default)]
    pub is_bot: bool,
}

#[derive(Deserialize)]
pub(super) struct Update {
    pub update_id: i64,
    pub message: Option<Message>,
    pub callback_query: Option<CallbackQuery>,
}

#[derive(Deserialize)]
pub(super) struct Message {
    pub chat: Chat,
    pub message_id: i64,
    pub from: Option<User>,
    pub text: Option<String>,
    pub caption: Option<String>,
    pub reply_to_message: Option<RepliedMessage>,
}

#[derive(Deserialize)]
pub(super) struct Chat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Deserialize)]
pub(super) struct RepliedMessage {
    pub message_id: i64,
    pub from: Option<User>,
    pub text: Option<String>,
    pub caption: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct CallbackQuery {
    pub id: String,
    pub from: User,
    pub message: Option<Message>,
    pub data: Option<String>,
}

#[derive(Deserialize)]
struct SentMessage {
    message_id: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rejection {
    UpdatesConflict,
    Webhook,
    Formatting,
    Other,
}

#[derive(Debug)]
pub(super) struct ApiError {
    pub(super) code: Option<u16>,
    message: String,
    rejection: Rejection,
    pub retry_after: Option<u64>,
}

impl ApiError {
    pub(super) fn transient(&self) -> bool {
        matches!(self.code, None | Some(408 | 409 | 429 | 500..=599))
    }

    /// Whether Telegram rejected the message's formatting.
    pub(super) fn unparsable(&self) -> bool {
        self.rejection == Rejection::Formatting
    }

    pub(super) fn updates_conflict(&self) -> bool {
        self.rejection == Rejection::UpdatesConflict
    }

    pub(super) fn webhook(&self) -> bool {
        self.rejection == Rejection::Webhook
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

impl Bot {
    pub(super) fn new(
        config: &TelegramConfig,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        validate_token(&config.token)?;
        let mut base = api_base(&config.api_base)?;
        base.set_path(&format!(
            "{}/bot{}/",
            base.path().trim_end_matches('/'),
            config.token
        ));
        let mut builder = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never());
        if is_loopback(&base) {
            builder = builder.no_proxy();
        }
        let client = builder.build()?;
        Ok(Self {
            client,
            base,
            token: Arc::from(config.token.as_str()),
            poll_timeout: config.poll_timeout,
        })
    }

    pub(super) fn exposes_token(&self, value: &str) -> bool {
        value == self.token.as_ref()
            || self
                .token
                .split_once(':')
                .is_some_and(|(_, secret)| value == secret)
    }

    pub(super) async fn get_me(&self) -> Result<User, ApiError> {
        self.call("getMe", json!({}), REQUEST_TIMEOUT).await
    }

    pub(super) async fn poll(&self, offset: i64, delay: Duration) -> Result<Vec<Update>, ApiError> {
        if !delay.is_zero() {
            time::sleep(delay).await;
        }
        self.call(
            "getUpdates",
            json!({
                "offset": offset, "timeout": self.poll_timeout.as_secs(),
                "allowed_updates": ["message", "callback_query"]
            }),
            self.poll_timeout.saturating_add(REQUEST_TIMEOUT),
        )
        .await
    }

    pub(super) async fn send(
        &self,
        chat_id: i64,
        reply_to: Option<i64>,
        text: &str,
        parse_mode: Option<&str>,
    ) -> Result<i64, ApiError> {
        let mut body = json!({"chat_id": chat_id, "text": text});
        if let Some(mode) = parse_mode {
            body["parse_mode"] = json!(mode);
        }
        if let Some(message_id) = reply_to {
            body["reply_parameters"] =
                json!({"message_id": message_id, "allow_sending_without_reply": true});
        }
        self.call::<SentMessage>("sendMessage", body, REQUEST_TIMEOUT)
            .await
            .map(|sent| sent.message_id)
    }

    pub(super) async fn set_reaction(
        &self,
        chat_id: i64,
        message_id: i64,
        emoji: Option<&str>,
    ) -> Result<(), ApiError> {
        let reaction: Vec<_> = emoji
            .map(|emoji| json!({"type": "emoji", "emoji": emoji}))
            .into_iter()
            .collect();
        self.call::<bool>(
            "setMessageReaction",
            json!({"chat_id": chat_id, "message_id": message_id, "reaction": reaction}),
            REQUEST_TIMEOUT,
        )
        .await
        .map(|_| ())
    }

    pub(super) async fn typing(&self, chat_id: i64) -> Result<(), ApiError> {
        self.call::<bool>(
            "sendChatAction",
            json!({"chat_id": chat_id, "action": "typing"}),
            REQUEST_TIMEOUT,
        )
        .await
        .map(|_| ())
    }

    pub(super) async fn send_prompt(
        &self,
        chat_id: i64,
        html: &str,
        buttons: &[Vec<Button>],
        reply_to: Option<i64>,
    ) -> Result<i64, ApiError> {
        let mut body = json!({
            "chat_id": chat_id, "text": html, "parse_mode": "HTML",
            "reply_markup": {"inline_keyboard": buttons}
        });
        if let Some(message_id) = reply_to {
            body["reply_parameters"] =
                json!({"message_id": message_id, "allow_sending_without_reply": true});
        }
        let sent: SentMessage = self.call("sendMessage", body, REQUEST_TIMEOUT).await?;
        Ok(sent.message_id)
    }

    pub(super) async fn edit_prompt(
        &self,
        chat_id: i64,
        message_id: i64,
        html: &str,
        buttons: &[Vec<Button>],
    ) -> Result<(), ApiError> {
        self.call::<Value>(
            "editMessageText",
            json!({
                "chat_id":chat_id, "message_id":message_id, "text":html, "parse_mode":"HTML",
                "reply_markup":{"inline_keyboard":buttons}
            }),
            REQUEST_TIMEOUT,
        )
        .await
        .map(|_| ())
    }

    pub(super) async fn remove_keyboard(&self, chat_id: i64, message_id: i64) {
        let result = self.call::<Value>("editMessageReplyMarkup", json!({
            "chat_id":chat_id, "message_id":message_id, "reply_markup":{"inline_keyboard":[]}
        }), REQUEST_TIMEOUT).await;
        if let Err(error) = result {
            tracing::debug!(channel = "telegram", %error, "Could not remove Telegram prompt buttons");
        }
    }

    pub(super) async fn answer_callback(&self, id: &str, notice: Option<&str>) {
        let mut body = json!({"callback_query_id":id});
        if let Some(notice) = notice {
            body["text"] = json!(notice);
        }
        if let Err(error) = self
            .call::<bool>("answerCallbackQuery", body, REQUEST_TIMEOUT)
            .await
        {
            tracing::warn!(channel = "telegram", %error, "Could not answer Telegram callback");
        }
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &'static str,
        body: Value,
        timeout: Duration,
    ) -> Result<T, ApiError> {
        let url = self.base.join(method).expect("fixed Bot API method");
        let transport_error = |error: reqwest::Error| ApiError {
            code: None,
            message: format!("Telegram {method}: {}", error.without_url()),
            rejection: Rejection::Other,
            retry_after: None,
        };
        for attempt in 0..=2 {
            let response = self
                .client
                .post(url.clone())
                .json(&body)
                .timeout(timeout)
                .send()
                .await
                .map_err(transport_error)?;
            let status = response.status();
            let (code, detail, retry_after) = match response.json::<Envelope<T>>().await {
                Ok(Envelope {
                    ok: true,
                    result: Some(result),
                    ..
                }) if status.is_success() => return Ok(result),
                Ok(envelope) => (
                    envelope.error_code,
                    envelope.description.unwrap_or_default(),
                    envelope.parameters.and_then(|params| params.retry_after),
                ),
                Err(error) if error.is_timeout() || error.is_body() => {
                    return Err(transport_error(error));
                }
                Err(_) => (None, String::new(), None),
            };
            let code = if status.is_success() {
                code.unwrap_or(status.as_u16())
            } else {
                status.as_u16()
            };
            let retry_after = (code == 429).then_some(retry_after.unwrap_or(1).min(86_400));
            if let Some(seconds) = retry_after.filter(|_| attempt < 2 && method != "getUpdates") {
                tracing::warn!(
                    channel = "telegram",
                    method,
                    seconds,
                    "Telegram rate limit; retrying"
                );
                time::sleep(Duration::from_secs(seconds)).await;
            } else {
                // Server-supplied descriptions can echo credentials, message bodies or IDs.
                let detail = detail.to_ascii_lowercase();
                let rejection = match code {
                    409 if detail.contains("webhook") => Rejection::Webhook,
                    409 if detail.contains("getupdates")
                        && (detail.contains("other") || detail.contains("terminated")) =>
                    {
                        Rejection::UpdatesConflict
                    }
                    400 if detail.contains("parse entities") => Rejection::Formatting,
                    _ => Rejection::Other,
                };
                let message = if code == 400 && detail.ends_with("chat not found") {
                    format!("Telegram {method} failed ({code}): chat not found")
                } else {
                    format!("Telegram {method} failed ({code})")
                };
                return Err(ApiError {
                    code: Some(code),
                    message,
                    rejection,
                    retry_after,
                });
            }
        }
        unreachable!("the final attempt returns a response or error")
    }
}

pub(super) fn validate_token(token: &str) -> Result<(), &'static str> {
    if token.is_empty()
        || !token
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b':' | b'_' | b'-'))
    {
        return Err("Invalid Telegram bot token");
    }
    Ok(())
}

pub(super) fn api_base(value: &str) -> Result<Url, &'static str> {
    let url = Url::parse(value).map_err(|_| "Invalid Telegram API base URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "Telegram API base must be an HTTP(S) URL without credentials, a query, or a fragment",
        );
    }
    Ok(url)
}

fn is_loopback(url: &Url) -> bool {
    if let Some(domain) = url.domain() {
        return domain.eq_ignore_ascii_case("localhost");
    }
    // For IP literals, socket_addrs uses the parsed address without DNS.
    url.socket_addrs(|| None)
        .is_ok_and(|addresses| addresses.iter().any(|address| address.ip().is_loopback()))
}

#[cfg(test)]
#[test]
fn recognizes_only_loopback_endpoint_hosts() {
    for (host, expected) in [
        ("127.0.0.1", true),
        ("127.1.2.3", true),
        ("[::1]", true),
        ("localhost", true),
        ("LOCALHOST", true),
        ("example.com", false),
        ("10.0.0.1", false),
        ("localhost.example.com", false),
    ] {
        let url = Url::parse(&format!("http://{host}/")).unwrap();
        assert_eq!(is_loopback(&url), expected, "{host}");
    }
}
