use std::{fmt, sync::Arc, time::Duration};

use reqwest::{Client, Url};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::time;

use crate::TelegramConfig;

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
}

#[derive(Deserialize)]
pub(super) struct Update {
    pub update_id: i64,
    pub message: Option<Message>,
}

#[derive(Deserialize)]
pub(super) struct Message {
    pub chat: Chat,
    pub message_id: i64,
    pub from: Option<User>,
    pub text: Option<String>,
    pub caption: Option<String>,
    pub reply_to_message: Option<Reply>,
}

#[derive(Deserialize)]
pub(super) struct Chat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Deserialize)]
pub(super) struct Reply {
    pub from: Option<User>,
}

#[derive(Debug)]
pub(super) struct ApiError {
    code: Option<u16>,
    message: String,
    pub retry_after: Option<u64>,
}

impl ApiError {
    pub(super) fn transient(&self) -> bool {
        matches!(self.code, None | Some(408 | 409 | 429 | 500..=599))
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
        if config.token.is_empty()
            || !config
                .token
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b':' | b'_' | b'-'))
        {
            return Err("invalid Telegram bot token".into());
        }
        let mut base = Url::parse(&config.api_base).map_err(|_| "invalid Telegram API base URL")?;
        if !matches!(base.scheme(), "http" | "https")
            || !base.has_host()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err("Telegram API base must be an HTTP(S) URL without credentials, a query, or a fragment".into());
        }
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

    pub(super) async fn get_me(&self) -> Result<User, ApiError> {
        self.call("getMe", json!({}), REQUEST_TIMEOUT).await
    }

    pub(super) async fn poll(&self, offset: i64, delay: Duration) -> Result<Vec<Update>, ApiError> {
        if !delay.is_zero() {
            time::sleep(delay).await;
        }
        self.call("getUpdates", json!({
            "offset": offset, "timeout": self.poll_timeout.as_secs(), "allowed_updates": ["message"]
        }), self.poll_timeout.saturating_add(REQUEST_TIMEOUT)).await
    }

    pub(super) async fn send(
        &self,
        chat_id: i64,
        reply_to: Option<i64>,
        text: &str,
    ) -> Result<(), ApiError> {
        let mut body = json!({"chat_id": chat_id, "text": text});
        if let Some(message_id) = reply_to {
            body["reply_parameters"] =
                json!({"message_id": message_id, "allow_sending_without_reply": true});
        }
        self.call::<Value>("sendMessage", body, REQUEST_TIMEOUT)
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
                    envelope
                        .description
                        .unwrap_or_else(|| "missing successful result".into()),
                    envelope.parameters.and_then(|params| params.retry_after),
                ),
                Err(error) if error.is_timeout() || error.is_body() => {
                    return Err(transport_error(error));
                }
                Err(_) => (None, "invalid Bot API response".into(), None),
            };
            let code = if status.is_success() {
                code.unwrap_or(status.as_u16())
            } else {
                status.as_u16()
            };
            let retry_after = (code == 429).then_some(retry_after.unwrap_or(1));
            if let Some(seconds) = retry_after.filter(|_| attempt < 2) {
                tracing::warn!(method, seconds, "Telegram rate limit; retrying");
                time::sleep(Duration::from_secs(seconds)).await;
            } else {
                let detail = detail.replace(self.token.as_ref(), "[redacted]");
                return Err(ApiError {
                    code: Some(code),
                    message: format!("Telegram {method} ({code}): {detail}"),
                    retry_after,
                });
            }
        }
        unreachable!("the final attempt returns a response or error")
    }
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
