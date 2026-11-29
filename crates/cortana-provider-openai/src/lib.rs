//! Streaming Chat Completions for OpenAI-compatible model endpoints.
#![warn(missing_docs)]

use std::{collections::BTreeMap, time::Duration};

use async_trait::async_trait;
use cortana_core::{
    AssistantMessage, BoxError, Delta, Image, LlmRequest, LlmResponse, Message, Model, ToolCall,
    Usage,
};
use reqwest::{Client, Response, StatusCode, Url, header};
use serde_json::{Map, Value, json};

/// Connection and request settings for an OpenAI-compatible endpoint.
#[derive(Clone)]
pub struct OpenAiConfig {
    /// API root, usually ending in `/v1`.
    ///
    /// The client uses the standard proxy environment variables. Loopback
    /// endpoints (`localhost`, `127.0.0.0/8`, and `::1`) connect directly.
    pub base_url: String,
    /// Optional bearer credential.
    pub api_key: Option<String>,
    /// Model name sent to the endpoint.
    pub model: String,
    /// Additional top-level request fields, such as `temperature`.
    /// The adapter sets `tool_choice` to `none` when the request lists tools and disables calls.
    pub extra: Map<String, Value>,
    /// Replay saved assistant reasoning as `reasoning_content`.
    pub echo_reasoning: bool,
    /// Additional attempts allowed before a response body starts.
    pub max_retries: usize,
    /// Connection establishment timeout.
    pub connect_timeout: Duration,
    /// Timeout between successive reads from the endpoint.
    pub read_timeout: Duration,
}

impl Default for OpenAiConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com/v1".into(),
            api_key: None,
            model: String::new(),
            extra: Map::new(),
            echo_reasoning: false,
            max_retries: 2,
            connect_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(300),
        }
    }
}

/// Reusable HTTP client implementing Cortana's [`Model`] trait.
pub struct OpenAiModel {
    endpoint: Url,
    authorization: Option<header::HeaderValue>,
    model: String,
    extra: Map<String, Value>,
    echo_reasoning: bool,
    max_retries: usize,
    client: Client,
}

impl OpenAiModel {
    /// Validate an explicit configuration and build a model client.
    pub fn new(config: OpenAiConfig) -> Result<Self, BoxError> {
        for key in ["model", "messages", "tools", "stream"] {
            if config.extra.contains_key(key) {
                return Err(format!("OpenAI extra contains reserved key {key:?}").into());
            }
        }
        if config.model.trim().is_empty() {
            return Err("OpenAI model must be set".into());
        }
        let mut endpoint = Url::parse(&config.base_url).map_err(|_| "invalid OpenAI base URL")?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || !endpoint.has_host()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err("OpenAI base URL must be an HTTP(S) API root without credentials, a query, or a fragment".into());
        }
        let path = format!("{}/chat/completions", endpoint.path().trim_end_matches('/'));
        endpoint.set_path(&path);
        let authorization = if let Some(key) = config.api_key {
            let mut value = header::HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| "invalid OpenAI API key")?;
            value.set_sensitive(true);
            Some(value)
        } else {
            None
        };
        let mut builder = Client::builder()
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.read_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never());
        if is_loopback(&endpoint) {
            builder = builder.no_proxy();
        }
        let client = builder.build()?;
        Ok(Self {
            endpoint,
            authorization,
            model: config.model,
            extra: config.extra,
            echo_reasoning: config.echo_reasoning,
            max_retries: config.max_retries,
            client,
        })
    }

    fn body(&self, request: &LlmRequest) -> Map<String, Value> {
        let mut messages = Vec::new();
        if !request.system.is_empty() {
            messages.push(json!({"role": "system", "content": request.system}));
        }
        let mut remaining = request.messages.iter().enumerate().peekable();
        let mut image_parts = Vec::new();
        while let Some((index, message)) = remaining.next() {
            let encoded = match message {
                Message::System(text) => json!({"role": "system", "content": text}),
                Message::User(text) => {
                    let images = user_images(request, index);
                    if images.is_empty() {
                        json!({"role": "user", "content": text})
                    } else {
                        let mut parts = Vec::new();
                        append_user_parts(&mut parts, text, images);
                        json!({"role": "user", "content": parts})
                    }
                }
                Message::Assistant(message) => {
                    let mut value = json!({"role": "assistant", "content": message.content});
                    if !message.tool_calls.is_empty() {
                        if message.content.is_empty() {
                            value["content"] = Value::Null;
                        }
                        value["tool_calls"] = Value::Array(
                            message
                                .tool_calls
                                .iter()
                                .map(|call| {
                                    let arguments = match &call.arguments {
                                        Value::String(raw) => raw.clone(),
                                        parsed => parsed.to_string(),
                                    };
                                    json!({"id": call.id, "type": "function", "function": {
                                        "name": call.name, "arguments": arguments
                                    }})
                                })
                                .collect(),
                        );
                    }
                    if self.echo_reasoning
                        && let Some(reasoning) = message
                            .provider_data
                            .as_ref()
                            .and_then(|data| data["reasoning_content"].as_str())
                    {
                        value["reasoning_content"] = json!(reasoning);
                    }
                    value
                }
                Message::Tool(result) => {
                    for image in &result.images {
                        image_parts.push(json!({
                            "type": "text",
                            "text": format!("Image from tool {} ({}):", result.name, result.call_id),
                        }));
                        image_parts.push(image_part(image));
                    }
                    json!({"role": "tool", "tool_call_id": result.call_id, "content": result.content})
                }
            };
            messages.push(encoded);
            // The whole tool reply block must be contiguous. Chat Completions accepts
            // image parts on a user message, so attach them after the block.
            if !image_parts.is_empty() && !matches!(remaining.peek(), Some((_, Message::Tool(_)))) {
                if let Some((index, Message::User(text))) =
                    remaining.next_if(|(_, message)| matches!(message, Message::User(_)))
                {
                    append_user_parts(&mut image_parts, text, user_images(request, index));
                }
                messages.push(json!({"role": "user", "content": std::mem::take(&mut image_parts)}));
            }
        }
        let mut body = self.extra.clone();
        body.insert("model".into(), json!(self.model));
        body.insert("messages".into(), Value::Array(messages));
        body.insert("stream".into(), Value::Bool(true));
        body.entry("stream_options")
            .or_insert_with(|| json!({"include_usage": true}));
        if !request.tools.is_empty() {
            body.insert("tools".into(), Value::Array(request.tools.iter().map(|tool| {
                json!({"type": "function", "function": {
                    "name": tool.name, "description": tool.description, "parameters": tool.parameters
                }})
            }).collect()));
            if request.disable_tool_calls {
                body.insert("tool_choice".into(), json!("none"));
            }
        }
        body
    }

    fn secret(&self) -> Option<&str> {
        self.authorization
            .as_ref()?
            .to_str()
            .ok()?
            .strip_prefix("Bearer ")
            .filter(|key| !key.is_empty())
    }

    fn redact(&self, text: &str) -> String {
        match self.secret() {
            Some(key) => text.replace(key, "[redacted]"),
            None => text.to_owned(),
        }
    }

    async fn status_error(&self, mut response: Response) -> BoxError {
        const LIMIT: usize = 2048;
        let status = response.status();
        let budget = LIMIT + self.secret().map_or(0, str::len) + 1;
        let mut bytes = Vec::new();
        while bytes.len() < budget {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    bytes.extend_from_slice(&chunk[..chunk.len().min(budget - bytes.len())])
                }
                Ok(None) => break,
                Err(error) if bytes.is_empty() => {
                    return format!(
                        "OpenAI HTTP {status} (reading error body: {})",
                        error.without_url()
                    )
                    .into();
                }
                Err(_) => break,
            }
        }
        let mut body = self.redact(&String::from_utf8_lossy(&bytes));
        if body.len() > LIMIT || bytes.len() == budget {
            let end = (0..=LIMIT.min(body.len()))
                .rev()
                .find(|&n| body.is_char_boundary(n))
                .unwrap_or(0);
            body.truncate(end);
            body.push('…');
        }
        format!("OpenAI HTTP {status}: {body}").into()
    }

    async fn stream(
        &self,
        mut response: Response,
        first: &[u8],
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let mut completion = Completion::default();
        let mut pending = Vec::new();
        let mut done = self.consume(first, &mut pending, &mut completion, on_delta)?;
        while !done {
            let Some(bytes) = response
                .chunk()
                .await
                .map_err(reqwest::Error::without_url)?
            else {
                self.consume(b"\n", &mut pending, &mut completion, on_delta)?;
                break;
            };
            done = self.consume(&bytes, &mut pending, &mut completion, on_delta)?;
        }
        Ok(completion.finish())
    }

    fn consume(
        &self,
        bytes: &[u8],
        pending: &mut Vec<u8>,
        completion: &mut Completion,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<bool, BoxError> {
        for slice in bytes.split_inclusive(|byte| *byte == b'\n') {
            pending.extend_from_slice(slice);
            if !slice.ends_with(b"\n") {
                continue;
            }
            if let Some(data) = pending.strip_prefix(b"data:") {
                let data = std::str::from_utf8(data)?.trim();
                match data {
                    "[DONE]" => return Ok(true),
                    "" | "ping" | "[PING]" | "keepalive" => (),
                    _ => {
                        let chunk: Value = serde_json::from_str(data)?;
                        if let Some(error) = chunk["error"].as_object() {
                            let detail = error.get("message").and_then(Value::as_str).map_or_else(
                                || Value::Object(error.clone()).to_string(),
                                str::to_owned,
                            );
                            return Err(
                                format!("OpenAI stream error: {}", self.redact(&detail)).into()
                            );
                        }
                        completion.add(&chunk, on_delta);
                    }
                }
            }
            pending.clear();
        }
        Ok(false)
    }
}

fn image_part(image: &Image) -> Value {
    json!({
        "type": "image_url",
        "image_url": {"url": format!("data:{};base64,{}", image.mime_type, image.data)},
    })
}

fn user_images(request: &LlmRequest, index: usize) -> &[Image] {
    request.user_images.get(&index).map_or(&[], Vec::as_slice)
}

fn append_user_parts(parts: &mut Vec<Value>, text: &str, images: &[Image]) {
    if !text.is_empty() {
        parts.push(json!({"type": "text", "text": text}));
    }
    parts.extend(images.iter().map(image_part));
}

#[async_trait]
impl Model for OpenAiModel {
    async fn complete(
        &self,
        request: &LlmRequest,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let body = self.body(request);
        for attempt in 0..=self.max_retries {
            let mut request = self
                .client
                .post(self.endpoint.clone())
                .json(&body)
                .header(header::ACCEPT, "text/event-stream");
            if let Some(auth) = &self.authorization {
                request = request.header(header::AUTHORIZATION, auth.clone());
            }
            let can_retry = attempt < self.max_retries;
            let fallback = (1 << attempt.min(5)).min(30);
            let error = match request.send().await {
                Ok(mut response) if response.status().is_success() => {
                    match response.chunk().await {
                        Ok(Some(first)) => return self.stream(response, &first, on_delta).await,
                        Ok(None) => return Err("OpenAI response had an empty stream".into()),
                        Err(error) => error,
                    }
                }
                Ok(response) => {
                    let status = response.status();
                    if !can_retry
                        || !(matches!(
                            status,
                            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
                        ) || status.is_server_error())
                    {
                        return Err(self.status_error(response).await);
                    }
                    let seconds = response
                        .headers()
                        .get(header::RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.parse::<u64>().ok())
                        .map_or(fallback, |seconds| seconds.min(30));
                    drop(response);
                    tracing::warn!(%status, seconds, "Retrying OpenAI request");
                    tokio::time::sleep(Duration::from_secs(seconds)).await;
                    continue;
                }
                Err(error) => error,
            };
            if !can_retry || !(error.is_connect() || error.is_timeout()) {
                return Err(error.without_url().into());
            }
            tracing::warn!(
                seconds = fallback,
                "Retrying OpenAI connection or timeout failure"
            );
            tokio::time::sleep(Duration::from_secs(fallback)).await;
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

#[derive(Default)]
struct Completion {
    text: String,
    reasoning: Option<String>,
    calls: BTreeMap<u64, PartialCall>,
    usage: Usage,
}

#[derive(Default)]
struct PartialCall {
    id: Option<String>,
    name: String,
    arguments: String,
}

impl Completion {
    fn add(&mut self, chunk: &Value, on_delta: &mut (dyn FnMut(Delta) + Send)) {
        if let Some(tokens) = chunk["usage"]["prompt_tokens"].as_u64() {
            self.usage.input_tokens = tokens;
        }
        if let Some(tokens) = chunk["usage"]["completion_tokens"].as_u64() {
            self.usage.output_tokens = tokens;
        }
        let delta = &chunk["choices"][0]["delta"];
        if let Some(text) = delta["content"].as_str() {
            self.text.push_str(text);
            on_delta(Delta::Text(text.to_owned()));
        }
        if let Some(text) = delta["reasoning_content"]
            .as_str()
            .or_else(|| delta["reasoning"].as_str())
        {
            self.reasoning
                .get_or_insert_with(String::new)
                .push_str(text);
            on_delta(Delta::Reasoning(text.to_owned()));
        }
        for data in delta["tool_calls"].as_array().into_iter().flatten() {
            let Some(index) = data["index"].as_u64() else {
                continue;
            };
            let call = self.calls.entry(index).or_default();
            if let Some(id) = data["id"].as_str().filter(|id| !id.is_empty()) {
                call.id = Some(id.to_owned());
            }
            if let Some(name) = data["function"]["name"]
                .as_str()
                .filter(|name| !name.is_empty())
            {
                call.name = name.to_owned();
            }
            if let Some(arguments) = data["function"]["arguments"].as_str() {
                call.arguments.push_str(arguments);
            }
        }
    }

    fn finish(self) -> LlmResponse {
        let tool_calls = self
            .calls
            .into_iter()
            .map(|(index, call)| {
                let arguments = if call.arguments.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(&call.arguments).unwrap_or(Value::String(call.arguments))
                };
                ToolCall {
                    id: call.id.unwrap_or_else(|| format!("call_{index}")),
                    name: call.name,
                    arguments,
                }
            })
            .collect();
        LlmResponse {
            message: AssistantMessage {
                content: self.text,
                tool_calls,
                provider_data: self
                    .reasoning
                    .map(|text| json!({"reasoning_content": text})),
            },
            usage: self.usage,
        }
    }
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
        let url = Url::parse(&format!("http://{host}/v1")).unwrap();
        assert_eq!(is_loopback(&url), expected, "{host}");
    }
}

#[cfg(test)]
mod user_image_tests {
    use cortana_core::ToolResult;

    use super::*;

    fn encoded(data: &str) -> Value {
        json!({"type":"image_url", "image_url":{"url":format!("data:image/png;base64,{data}")}})
    }

    fn png(data: &str) -> Image {
        Image {
            mime_type: "image/png".into(),
            data: data.into(),
        }
    }

    fn model() -> OpenAiModel {
        OpenAiModel::new(OpenAiConfig {
            model: "test".into(),
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn encodes_user_images_by_message_index_and_ignores_other_indices() {
        let request = LlmRequest {
            system: "persona".into(),
            messages: vec![
                Message::User("legacy".into()),
                Message::System("guidance".into()),
                Message::User("caption".into()),
                Message::User("".into()),
                Message::User("empty image list".into()),
                Message::User("".into()),
            ],
            user_images: BTreeMap::from([
                (1, vec![png("bad1")]),
                (2, vec![png("YQ=="), png("Yg==")]),
                (3, vec![png("Yw==")]),
                (4, Vec::new()),
                (50, vec![png("bad2")]),
            ]),
            ..Default::default()
        };
        assert_eq!(
            model().body(&request)["messages"],
            json!([
                {"role":"system","content":"persona"},
                {"role":"user","content":"legacy"},
                {"role":"system","content":"guidance"},
                {"role":"user","content":[{"type":"text","text":"caption"}, encoded("YQ=="), encoded("Yg==")]},
                {"role":"user","content":[encoded("Yw==")]},
                {"role":"user","content":"empty image list"},
                {"role":"user","content":""},
            ])
        );
    }

    #[test]
    fn folds_owner_images_after_tool_images_with_optional_caption() {
        let model = model();
        for caption in ["", "see this too"] {
            let request = LlmRequest {
                messages: vec![
                    Message::Tool(ToolResult {
                        call_id: "a".into(),
                        name: "file_read".into(),
                        content: "result".into(),
                        is_error: false,
                        images: vec![png("YQ==")],
                    }),
                    Message::User(caption.into()),
                    Message::User("following".into()),
                ],
                user_images: BTreeMap::from([
                    (0, vec![png("ignored")]),
                    (1, vec![png("Yg=="), png("Yw==")]),
                    (2, vec![png("ZA==")]),
                ]),
                ..Default::default()
            };
            let mut parts = vec![
                json!({"type":"text","text":"Image from tool file_read (a):"}),
                encoded("YQ=="),
            ];
            if !caption.is_empty() {
                parts.push(json!({"type":"text","text":caption}));
            }
            parts.extend([encoded("Yg=="), encoded("Yw==")]);
            assert_eq!(
                model.body(&request)["messages"],
                json!([
                    {"role":"tool","tool_call_id":"a","content":"result"},
                    {"role":"user","content":parts},
                    {"role":"user","content":[{"type":"text","text":"following"}, encoded("ZA==")]},
                ])
            );
        }
    }
}
