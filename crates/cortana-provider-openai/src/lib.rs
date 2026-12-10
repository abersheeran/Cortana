//! Streaming Chat Completions for OpenAI-compatible model endpoints.
#![warn(missing_docs)]

mod http;

use std::{collections::BTreeMap, time::Duration};

use async_trait::async_trait;
use cortana_core::{
    AssistantMessage, BoxError, Delta, Image, LlmRequest, LlmResponse, Message, Model, ModelError,
    ToolCall, Usage,
};
use reqwest::{Client, Response, Url, header};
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
    /// Additional attempts allowed after transient request or stream failures.
    pub max_retries: usize,
    /// Backoff before the first retry.
    pub retry_base_delay: Duration,
    /// Maximum backoff, including any Retry-After hint.
    pub retry_max_delay: Duration,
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
            max_retries: 5,
            retry_base_delay: Duration::from_secs(1),
            retry_max_delay: Duration::from_secs(60),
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
    retry_base_delay: Duration,
    retry_max_delay: Duration,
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
        let client = builder.build().map_err(reqwest::Error::without_url)?;
        Ok(Self {
            endpoint,
            authorization,
            model: config.model,
            extra: config.extra,
            echo_reasoning: config.echo_reasoning,
            max_retries: config.max_retries,
            retry_base_delay: config.retry_base_delay,
            retry_max_delay: config.retry_max_delay,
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

    async fn stream(
        &self,
        mut response: Response,
        completion: &mut Completion,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<(), ModelError> {
        let mut pending = Vec::new();
        loop {
            let Some(bytes) = response
                .chunk()
                .await
                .map_err(|error| http::transport_error("OpenAI stream interrupted", error, true))?
            else {
                self.consume(b"\n", true, &mut pending, completion, on_delta)?;
                break;
            };
            if self.consume(&bytes, false, &mut pending, completion, on_delta)? {
                break;
            }
        }
        if !completion.has_output && !completion.has_finish_reason {
            return Err(ModelError::new("OpenAI response had an empty stream", true));
        }
        Ok(())
    }

    fn consume(
        &self,
        bytes: &[u8],
        eof: bool,
        pending: &mut Vec<u8>,
        completion: &mut Completion,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<bool, ModelError> {
        for slice in bytes.split_inclusive(|byte| *byte == b'\n') {
            pending.extend_from_slice(slice);
            if !slice.ends_with(b"\n") {
                continue;
            }
            // Exclude the line terminator so an incomplete UTF-8 sequence at EOF can be detected.
            let line = &pending[..pending.len() - 1];
            if let Some(data) = line.strip_prefix(b"data:") {
                let data = std::str::from_utf8(data)
                    .map_err(|error| {
                        if eof && error.error_len().is_none() {
                            ModelError::new("OpenAI stream ended with truncated UTF-8", true)
                        } else {
                            ModelError::new("OpenAI stream contained invalid UTF-8", false)
                        }
                    })?
                    .trim();
                match data {
                    "[DONE]" => return Ok(true),
                    "" | "ping" | "[PING]" | "keepalive" => (),
                    _ => {
                        let chunk: Value = serde_json::from_str(data).map_err(|error| {
                            if eof && error.is_eof() {
                                ModelError::new("OpenAI stream ended with truncated JSON", true)
                            } else {
                                ModelError::new("OpenAI stream contained invalid JSON", false)
                            }
                        })?;
                        if let Some(error) = chunk.get("error").filter(|error| !error.is_null()) {
                            return Err(stream_error(
                                error,
                                http::secret(self.authorization.as_ref()),
                            ));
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

const PERMANENT_STREAM_CATEGORIES: &[&str] = &[
    "invalid_request_error",
    "authentication_error",
    "permission_error",
    "not_found_error",
    "invalid_api_key",
    "insufficient_quota",
    "billing_hard_limit_reached",
    "context_length_exceeded",
    "content_policy_violation",
    "model_not_found",
    "unsupported_value",
];

const PERMANENT_STREAM_MESSAGES: &[&str] = &[
    "invalid_request_error",
    "authentication_error",
    "permission_error",
    "invalid api key",
    "invalid_api_key",
    "insufficient_quota",
    "insufficient quota",
    "billing_hard_limit_reached",
    "context_length_exceeded",
    "maximum context length",
    "content_policy_violation",
    "model_not_found",
];

const TRANSIENT_STREAM_CATEGORIES: &[&str] = &[
    "server_error",
    "api_error",
    "overloaded_error",
    "rate_limit_error",
    "rate_limit_exceeded",
    "too_many_requests",
    "timeout",
    "request_timeout",
    "service_unavailable",
    "temporarily_unavailable",
    "unavailable",
    "internal_error",
    "bad_gateway",
    "gateway_timeout",
    "upstream_error",
    "upstream_timeout",
    "upstream_unavailable",
    "upstream_connection_error",
    "upstream_closed",
    "upstream_reset",
    "stream_error",
    "connection_error",
    "connection_lost",
    "connection_reset",
    "connection_closed",
    "network_error",
    "transport_error",
    "proxy_error",
    "unexpected_eof",
    "eof",
    "broken_pipe",
];

const TRANSIENT_STREAM_MESSAGES: &[&str] = &[
    "unexpected eof",
    "unexpected end of",
    "connection lost",
    "connection reset",
    "connection closed",
    "connection aborted",
    "connection refused",
    "connection dropped",
    "connection error",
    "broken pipe",
    "socket hang up",
    "econnreset",
    "econnrefused",
    "econnaborted",
    "epipe",
    "etimedout",
    "stream closed",
    "stream interrupted",
    "stream ended unexpectedly",
    "stream reset",
    "stream error",
    "rst_stream",
    "goaway",
    "timed out",
    "timeout",
    "rate limit",
    "too many requests",
    "overloaded",
    "server is busy",
    "temporarily unavailable",
    "service unavailable",
    "bad gateway",
    "gateway timeout",
    "internal server error",
    "upstream error",
    "upstream closed",
    "upstream disconnected",
    "upstream timeout",
    "upstream reset",
    "upstream unavailable",
];

fn stream_error(error: &Value, secret: Option<&str>) -> ModelError {
    let fields = [
        &error["status"],
        &error["status_code"],
        &error["code"],
        &error["type"],
    ];
    let status = fields.iter().find_map(|value| {
        value
            .as_u64()
            .and_then(|code| u16::try_from(code).ok())
            .or_else(|| value.as_str()?.trim().parse().ok())
            .filter(|code| (100..=599).contains(code))
    });
    let detail = error["message"]
        .as_str()
        .or_else(|| error.as_str())
        .map_or_else(|| error.to_string(), str::to_owned);
    let detail = http::error_detail(&detail, secret, false);
    if let Some(status) = status {
        return ModelError::http(
            status,
            format!("OpenAI stream error (HTTP {status}): {detail}"),
            http::retryable_status(status),
        );
    }

    let categories = fields.map(|value| {
        value
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
    });
    let lower_detail = detail.to_ascii_lowercase();
    let permanent = categories
        .iter()
        .any(|kind| PERMANENT_STREAM_CATEGORIES.contains(&kind.as_str()))
        || PERMANENT_STREAM_MESSAGES
            .iter()
            .any(|&marker| lower_detail.contains(marker));
    let retryable = !permanent
        && (categories
            .iter()
            .any(|kind| TRANSIENT_STREAM_CATEGORIES.contains(&kind.as_str()))
            || TRANSIENT_STREAM_MESSAGES
                .iter()
                .any(|&marker| lower_detail.contains(marker)));
    ModelError::new(format!("OpenAI stream error: {detail}"), retryable)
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
            let (status, retry_after) = match request.send().await {
                Ok(response) => {
                    let retry_after = http::retry_after(&response);
                    let status = response.status().as_u16();
                    if response.status().is_success() {
                        let mut completion = Completion::default();
                        match self.stream(response, &mut completion, on_delta).await {
                            Ok(()) => return Ok(completion.finish()),
                            Err(error) if error.is_retryable() && attempt < self.max_retries => {
                                if completion.emitted_delta {
                                    on_delta(Delta::Reset);
                                }
                                (error.status(), retry_after)
                            }
                            Err(error) => return Err(error.into()),
                        }
                    } else if http::retryable_status(status) && attempt < self.max_retries {
                        (Some(status), retry_after)
                    } else {
                        let secret = http::secret(self.authorization.as_ref());
                        return Err(http::status_error("OpenAI", response, secret).await.into());
                    }
                }
                Err(error) => {
                    let error = http::request_error("OpenAI request failed", error);
                    if !error.is_retryable() || attempt == self.max_retries {
                        return Err(error.into());
                    }
                    (error.status(), None)
                }
            };
            http::wait_to_retry(
                attempt,
                self.max_retries,
                self.retry_base_delay,
                self.retry_max_delay,
                status,
                retry_after,
            )
            .await;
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
    has_output: bool,
    has_finish_reason: bool,
    emitted_delta: bool,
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
        let choice = &chunk["choices"][0];
        self.has_finish_reason |= choice["finish_reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty());
        let delta = &choice["delta"];
        if let Some(text) = delta["content"].as_str().filter(|text| !text.is_empty()) {
            self.has_output = true;
            self.text.push_str(text);
            self.emitted_delta = true;
            on_delta(Delta::Text(text.to_owned()));
        }
        let reasoning = ["reasoning_content", "reasoning"]
            .into_iter()
            .filter_map(|key| delta[key].as_str())
            .find(|text| !text.is_empty())
            .map_or_else(
                || {
                    delta["reasoning_details"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|detail| match detail["type"].as_str() {
                            Some("reasoning.text") => detail["text"].as_str(),
                            Some("reasoning.summary") => detail["summary"].as_str(),
                            _ => None,
                        })
                        .collect::<String>()
                },
                str::to_owned,
            );
        if !reasoning.is_empty() {
            self.has_output = true;
            self.reasoning
                .get_or_insert_with(String::new)
                .push_str(&reasoning);
            self.emitted_delta = true;
            on_delta(Delta::Reasoning(reasoning));
        }
        for data in delta["tool_calls"].as_array().into_iter().flatten() {
            let Some(index) = data["index"].as_u64() else {
                continue;
            };
            let id = data["id"].as_str().filter(|id| !id.is_empty());
            let name = data["function"]["name"]
                .as_str()
                .filter(|name| !name.is_empty());
            let arguments = data["function"]["arguments"]
                .as_str()
                .filter(|args| !args.is_empty());
            if id.is_none() && name.is_none() && arguments.is_none() {
                continue;
            }
            self.has_output = true;
            let call = self.calls.entry(index).or_default();
            if let Some(id) = id {
                call.id = Some(id.to_owned());
            }
            if let Some(name) = name {
                call.name = name.to_owned();
            }
            if let Some(arguments) = arguments {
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
mod stream_tests {
    use super::*;

    #[test]
    fn reasoning_details_stream_and_save_with_legacy_fields_taking_priority() {
        let model = OpenAiModel::new(OpenAiConfig {
            model: "offline".into(),
            ..Default::default()
        })
        .unwrap();
        let mut completion = Completion::default();
        let mut pending = Vec::new();
        let mut deltas = Vec::new();
        for delta in [
            json!({"reasoning_details":[{"type":"reasoning.encrypted", "text":"hidden"}]}),
            json!({"reasoning_content":"", "reasoning":"", "reasoning_details":[
                {"type":"reasoning.text", "text":"Check "},
                {"type":"reasoning.text", "text":""},
                {"type":"reasoning.summary", "summary":"the records. "}
            ]}),
            json!({"reasoning_details":[{"type":"reasoning.summary", "summary":"Compare. "}]}),
            json!({"reasoning_content":"First. ", "reasoning":"duplicate", "reasoning_details":[
                {"type":"reasoning.text", "text":"duplicate"}
            ]}),
            json!({"reasoning_content":"", "reasoning":"Done.", "reasoning_details":[
                {"type":"reasoning.summary", "summary":"duplicate"}
            ]}),
        ] {
            let chunk = json!({"choices":[{"delta":delta}]});
            model
                .consume(
                    format!("data: {chunk}\n").as_bytes(),
                    false,
                    &mut pending,
                    &mut completion,
                    &mut |delta| match delta {
                        Delta::Reasoning(text) => deltas.push(text),
                        Delta::Text(_) => panic!("emitted a text delta"),
                        Delta::Reset => panic!("emitted a reset"),
                    },
                )
                .unwrap();
        }
        assert!(completion.has_output);
        assert_eq!(
            deltas,
            ["Check the records. ", "Compare. ", "First. ", "Done."]
        );
        assert_eq!(
            completion.finish().message.provider_data,
            Some(json!({"reasoning_content":"Check the records. Compare. First. Done."}))
        );
    }

    #[test]
    fn tracks_model_output_separately_from_emitted_deltas() {
        let model = OpenAiModel::new(OpenAiConfig {
            model: "offline".into(),
            ..Default::default()
        })
        .unwrap();
        let mut completion = Completion::default();
        let mut pending = Vec::new();
        let metadata = b": keepalive\n\ndata: ping\ndata: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\",\"tool_calls\":[{\"index\":0}]}}]}\n";
        model
            .consume(metadata, false, &mut pending, &mut completion, &mut |_| {
                panic!("metadata emitted a delta")
            })
            .unwrap();
        assert!(!completion.has_output);
        assert!(!completion.has_finish_reason);
        assert!(!completion.emitted_delta);
        let error = model
            .consume(
                b"data: {\"error\":{\"type\":\"overloaded_error\"}}\n",
                false,
                &mut pending,
                &mut completion,
                &mut |_| panic!("error emitted a delta"),
            )
            .unwrap_err();
        assert!(error.is_retryable());
        assert!(!completion.has_output);

        for (delta, expected) in [
            (json!({"content":"text"}), vec![Delta::Text("text".into())]),
            (
                json!({"reasoning":"plan"}),
                vec![Delta::Reasoning("plan".into())],
            ),
            (
                json!({"tool_calls":[{"index":0,"function":{"name":"lookup","arguments":""}}]}),
                vec![],
            ),
        ] {
            let mut completion = Completion::default();
            let mut emitted = Vec::new();
            let chunk = json!({"choices":[{"delta":delta}]});
            model
                .consume(
                    format!("data: {chunk}\n").as_bytes(),
                    false,
                    &mut Vec::new(),
                    &mut completion,
                    &mut |delta| emitted.push(delta),
                )
                .unwrap();
            assert!(completion.has_output, "{delta}");
            assert_eq!(completion.emitted_delta, !expected.is_empty(), "{delta}");
            assert_eq!(emitted, expected);
        }
    }

    #[test]
    fn incomplete_frames_are_retryable_only_at_eof() {
        let model = OpenAiModel::new(OpenAiConfig {
            model: "offline".into(),
            ..Default::default()
        })
        .unwrap();
        for (line, incomplete, format) in [
            (&b"data: {\"text\":\"cut"[..], true, "JSON"),
            (&b"data: {bad}"[..], false, "JSON"),
            (&b"data: {\"text\":\"\xf0\x9f"[..], true, "UTF-8"),
            (&b"data: {\"text\":\"\xff"[..], false, "UTF-8"),
        ] {
            for eof in [false, true] {
                let retryable = eof && incomplete;
                let mut pending = line.to_vec();
                let error = model
                    .consume(
                        b"\n",
                        eof,
                        &mut pending,
                        &mut Completion::default(),
                        &mut |_| panic!("invalid frame emitted a delta"),
                    )
                    .unwrap_err();
                assert_eq!(error.is_retryable(), retryable, "{line:?}, eof={eof}");
                let expected = if retryable {
                    format!("OpenAI stream ended with truncated {format}")
                } else {
                    format!("OpenAI stream contained invalid {format}")
                };
                assert_eq!(error.to_string(), expected);
            }
        }
    }

    #[test]
    fn stream_errors_classify_explicit_statuses_and_symbolic_signals() {
        for (payload, status, retryable) in [
            (json!({"code":"529"}), Some(529), true),
            (json!({"status":429}), Some(429), true),
            (json!({"status_code":" 503 ","code":400}), Some(503), true),
            (json!({"status":600,"type":502}), Some(502), true),
            (json!({"type":"overloaded_error"}), None, true),
            (json!({"code":"timeout"}), None, true),
            (json!({"type":" API_ERROR "}), None, true),
            (json!({"code":"upstream_reset"}), None, true),
            (
                json!({"message":"ChatGPT: connection lost mid-reply (unexpected EOF)"}),
                None,
                true,
            ),
            (json!("Disconnected (ECONNRESET)"), None, true),
            (json!({"type":"invalid_request_error"}), None, false),
            (
                json!({"status":401,"type":"server_error","message":"unexpected EOF"}),
                Some(401),
                false,
            ),
            (
                json!({"code":"unsupported_value","type":"api_error","message":"connection lost"}),
                None,
                false,
            ),
            (
                json!({"type":"rate_limit_error","message":"INSUFFICIENT QUOTA: rate limit"}),
                None,
                false,
            ),
            (json!({"message":"opaque"}), None, false),
            (json!({"message":"temporarily broken"}), None, false),
        ] {
            let error = stream_error(&payload, None);
            assert_eq!(error.status(), status, "{payload}");
            assert_eq!(error.is_retryable(), retryable, "{payload}");
        }
    }

    #[test]
    fn stream_error_message_is_classified_after_redaction() {
        let error = stream_error(
            &json!({"message":"opaque timeout at https://example.test/path/econnreset"}),
            Some("timeout"),
        );
        assert!(!error.is_retryable());
        assert_eq!(
            error.to_string(),
            "OpenAI stream error: opaque [redacted] at [redacted]"
        );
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
