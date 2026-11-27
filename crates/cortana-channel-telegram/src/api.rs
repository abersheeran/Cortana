use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use reqwest::{Client, Url};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::time;

use crate::{
    Button, DownloadedFile, IncomingAttachment, MediaKind, OutboundMedia, SendMediaKind, SentMedia,
    TelegramConfig, markdown, media::File,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const FILE_TIMEOUT: Duration = Duration::from_secs(120);
const MIB: usize = 1024 * 1024;

#[derive(Clone)]
pub(super) struct Bot {
    client: Client,
    base: Url,
    file_base: Url,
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
    pub media_group_id: Option<String>,
    photo: Option<Vec<File>>,
    animation: Option<File>,
    document: Option<File>,
    video: Option<File>,
    video_note: Option<File>,
    audio: Option<File>,
    voice: Option<File>,
    sticker: Option<File>,
}

impl Message {
    pub(super) fn take_attachment(&mut self) -> Option<IncomingAttachment> {
        self.photo
            .take()
            .and_then(|photos| photos.into_iter().max_by_key(File::photo_rank))
            .map(|photo| photo.attachment(MediaKind::Photo))
            .or_else(|| {
                self.animation
                    .take()
                    .map(|file| file.attachment(MediaKind::Animation))
            })
            .or_else(|| {
                self.document
                    .take()
                    .map(|file| file.attachment(MediaKind::Document))
            })
            .or_else(|| {
                self.video
                    .take()
                    .map(|file| file.attachment(MediaKind::Video))
            })
            .or_else(|| {
                self.video_note
                    .take()
                    .map(|file| file.attachment(MediaKind::VideoNote))
            })
            .or_else(|| {
                self.audio
                    .take()
                    .map(|file| file.attachment(MediaKind::Audio))
            })
            .or_else(|| {
                self.voice
                    .take()
                    .map(|file| file.attachment(MediaKind::Voice))
            })
            .or_else(|| {
                self.sticker
                    .take()
                    .map(|file| file.attachment(MediaKind::Sticker))
            })
    }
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

#[derive(Deserialize)]
struct FileInfo {
    file_size: Option<u64>,
    file_path: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rejection {
    UpdatesConflict,
    Webhook,
    Formatting,
    PhotoProcessing,
    Other,
}

/// A Telegram API, transport, or media validation error with redacted details.
#[derive(Debug)]
pub struct ApiError {
    pub(super) code: Option<u16>,
    message: String,
    rejection: Rejection,
    pub(super) retry_after: Option<u64>,
}

impl ApiError {
    /// HTTP or Bot API status code, if Telegram returned one.
    pub fn status_code(&self) -> Option<u16> {
        self.code
    }

    pub(super) fn local(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
            rejection: Rejection::Other,
            retry_after: None,
        }
    }

    fn transport(method: &str, error: reqwest::Error) -> Self {
        // Even nested transport errors may contain the token-bearing URL.
        let reason = if error.is_timeout() {
            "request timed out"
        } else if error.is_connect() {
            "connection failed"
        } else {
            "request failed"
        };
        Self::local(format!("Telegram {method}: {reason}"))
    }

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
        let mut file_base = base.clone();
        file_base.set_path(&format!(
            "{}/file/bot{}/",
            base.path().trim_end_matches('/'),
            config.token
        ));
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
            file_base,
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

    pub(super) async fn download(
        &self,
        file_id: &str,
        max_bytes: usize,
    ) -> Result<DownloadedFile, ApiError> {
        let info: FileInfo = self
            .call("getFile", json!({"file_id": file_id}), REQUEST_TIMEOUT)
            .await?;
        let path = info
            .file_path
            .as_deref()
            .filter(|path| {
                !path.is_empty()
                    && !path.contains(['\\', '?', '#'])
                    && !path.chars().any(char::is_control)
                    && path
                        .split('/')
                        .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
            })
            .ok_or_else(|| ApiError::local("Telegram returned an invalid file path"))?;
        let too_large = || {
            ApiError::local(format!(
                "Telegram file exceeds the {max_bytes}-byte download limit"
            ))
        };
        if info.file_size.is_some_and(|size| size > max_bytes as u64) {
            return Err(too_large());
        }
        let mut url = self.file_base.clone();
        url.path_segments_mut()
            .expect("HTTP URL")
            .pop_if_empty()
            .extend(path.split('/'));
        let error = |error| ApiError::transport("file download", error);
        let mut response = self
            .client
            .get(url)
            .timeout(FILE_TIMEOUT)
            .send()
            .await
            .map_err(error)?;
        if !response.status().is_success() {
            let code = response.status().as_u16();
            return Err(ApiError {
                code: Some(code),
                ..ApiError::local(format!("Telegram file download failed ({code})"))
            });
        }
        if response
            .content_length()
            .is_some_and(|size| size > max_bytes as u64)
        {
            return Err(too_large());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(error)? {
            if chunk.len() > max_bytes - bytes.len() {
                return Err(too_large());
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(DownloadedFile { bytes })
    }

    pub(super) async fn send_media(
        &self,
        chat_id: i64,
        reply_to: Option<i64>,
        media: &OutboundMedia,
    ) -> Result<SentMedia, ApiError> {
        let size = media.bytes.len();
        if size == 0 || size > 50 * MIB {
            return Err(ApiError::local(
                "Telegram uploads must be between 1 byte and 50 MiB",
            ));
        }
        let mut kind = media.kind;
        if kind == SendMediaKind::Photo && size > 10 * MIB {
            if !media.fallback_to_document {
                return Err(ApiError::local("Telegram photos must be at most 10 MiB"));
            }
            kind = SendMediaKind::Document;
        }
        let html = media
            .caption
            .as_deref()
            .map(markdown::render)
            .filter(|text| !text.is_empty());
        let plain = html.as_deref().map(markdown::plain);
        if plain
            .as_ref()
            .is_some_and(|text| text.encode_utf16().count() > 1024)
        {
            return Err(ApiError::local(
                "Telegram captions must be at most 1,024 visible UTF-16 units",
            ));
        }
        let mut html_mode = html.is_some();
        loop {
            let (method, field) = kind.endpoint();
            let mut fields = vec![("chat_id", chat_id.to_string())];
            let caption = if html_mode { &html } else { &plain };
            if let Some(caption) = caption {
                fields.push(("caption", caption.clone()));
            }
            if html_mode {
                fields.push(("parse_mode", "HTML".into()));
            }
            if let Some(message_id) = reply_to {
                fields.push((
                    "reply_parameters",
                    json!({"message_id": message_id, "allow_sending_without_reply": true})
                        .to_string(),
                ));
            }
            let (boundary, body) = multipart(&fields, field, media);
            let request = self
                .client
                .post(self.base.join(method).expect("fixed Bot API method"))
                .header(
                    reqwest::header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(body)
                .timeout(FILE_TIMEOUT);
            match self.request::<SentMessage>(method, request).await {
                Ok(sent) => {
                    return Ok(SentMedia {
                        message_id: sent.message_id,
                        kind,
                    });
                }
                Err(error) if html_mode && error.unparsable() => html_mode = false,
                Err(error)
                    if kind == SendMediaKind::Photo
                        && media.fallback_to_document
                        && error.rejection == Rejection::PhotoProcessing =>
                {
                    kind = SendMediaKind::Document
                }
                Err(error) => return Err(error),
            }
        }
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
        self.request(method, self.client.post(url).json(&body).timeout(timeout))
            .await
    }

    async fn request<T: DeserializeOwned>(
        &self,
        method: &'static str,
        request: reqwest::RequestBuilder,
    ) -> Result<T, ApiError> {
        let transport_error = |error| ApiError::transport(method, error);
        for attempt in 0..=2 {
            let response = request
                .try_clone()
                .expect("Bot API request has a reusable body")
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
                    400 if [
                        "photo_invalid_dimensions",
                        "image_process_failed",
                        "photo_ext_invalid",
                        "photo_save_file_invalid",
                    ]
                    .iter()
                    .any(|reason| detail.contains(reason)) =>
                    {
                        Rejection::PhotoProcessing
                    }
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

fn multipart(
    fields: &[(&str, String)],
    file_field: &str,
    media: &OutboundMedia,
) -> (String, Vec<u8>) {
    use std::io::Write;

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let boundary = loop {
        let candidate = format!("CortanaForm{:016x}", NEXT.fetch_add(1, Ordering::Relaxed));
        let delimiter = format!("--{candidate}");
        let contains_delimiter = |bytes: &[u8]| {
            bytes
                .windows(delimiter.len())
                .any(|window| window == delimiter.as_bytes())
        };
        if !contains_delimiter(&media.bytes)
            && !fields
                .iter()
                .any(|(_, text)| contains_delimiter(text.as_bytes()))
        {
            break candidate;
        }
    };
    let mut body = Vec::with_capacity(
        media.bytes.len() + fields.iter().map(|(_, value)| value.len()).sum::<usize>() + 1024,
    );
    for (name, value) in fields {
        write!(
            body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
        .expect("writing to a vector");
    }
    let mut file_name = String::new();
    for ch in media.file_name.chars().filter(|ch| !ch.is_control()) {
        if matches!(ch, '"' | '\\') {
            file_name.push('\\');
        }
        file_name.push(ch);
    }
    if file_name.trim().is_empty() {
        file_name = "file".into();
    }
    let mime_type: String = media
        .mime_type
        .chars()
        .filter(|ch| !ch.is_control())
        .collect();
    let mime_token = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
    };
    let mime_type = if mime_type
        .split_once('/')
        .is_some_and(|(kind, subtype)| mime_token(kind) && mime_token(subtype))
    {
        mime_type.as_str()
    } else {
        "application/octet-stream"
    };
    write!(body, "--{boundary}\r\nContent-Disposition: form-data; name=\"{file_field}\"; filename=\"{file_name}\"\r\nContent-Type: {mime_type}\r\n\r\n")
        .expect("writing to a vector");
    body.extend_from_slice(&media.bytes);
    write!(body, "\r\n--{boundary}--\r\n").expect("writing to a vector");
    (boundary, body)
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
