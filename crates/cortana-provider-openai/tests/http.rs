use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use cortana_core::{
    AssistantMessage, Delta, Image, LlmRequest, Message, Model, ToolCall, ToolResult, ToolSpec,
    Usage,
};
use cortana_provider_openai::{OpenAiConfig, OpenAiModel};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
};

struct Request {
    line: String,
    headers: HashMap<String, String>,
    body: Value,
}

struct Mock {
    base_url: String,
    requests: Arc<Mutex<Vec<Request>>>,
    server: JoinHandle<()>,
}

impl Mock {
    async fn start(replies: Vec<Vec<u8>>) -> Self {
        Self::with_first_body_delay(replies, None).await
    }

    async fn with_first_body_delay(replies: Vec<Vec<u8>>, mut delay: Option<Duration>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let mut replies = VecDeque::from(replies);
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let mut headers = HashMap::new();
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).await.unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    let (name, value) = header.split_once(':').unwrap();
                    headers.insert(name.to_lowercase(), value.trim().to_owned());
                }
                let mut body = vec![0; headers["content-length"].parse().unwrap()];
                reader.read_exact(&mut body).await.unwrap();
                log.lock().unwrap().push(Request {
                    line: line.trim().into(),
                    headers,
                    body: serde_json::from_slice(&body).unwrap(),
                });
                let reply = replies
                    .pop_front()
                    .unwrap_or_else(|| plain("200 OK", "", "data: [DONE]\n"));
                let mut body = reply.as_slice();
                if let Some(delay) = delay.take() {
                    let end = body
                        .windows(4)
                        .position(|part| part == b"\r\n\r\n")
                        .unwrap()
                        + 4;
                    let (headers, rest) = body.split_at(end);
                    stream.write_all(headers).await.unwrap();
                    tokio::time::sleep(delay).await;
                    body = rest;
                }
                let _ = stream.write_all(body).await;
            }
        });
        Self {
            base_url,
            requests,
            server,
        }
    }

    fn config(&self) -> OpenAiConfig {
        OpenAiConfig {
            base_url: format!("{}/v1/", self.base_url),
            model: "unit-model".into(),
            read_timeout: Duration::from_secs(5),
            ..Default::default()
        }
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn plain(status: &str, headers: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn chunked(chunks: &[&[u8]], terminated: bool) -> Vec<u8> {
    let mut body = b"HTTP/1.1 200 OK\r\nConnection: close\r\nTransfer-Encoding: chunked\r\nContent-Type: text/event-stream\r\n\r\n".to_vec();
    for chunk in chunks {
        body.extend(format!("{:x}\r\n", chunk.len()).as_bytes());
        body.extend(*chunk);
        body.extend(b"\r\n");
    }
    if terminated {
        body.extend(b"0\r\n\r\n");
    }
    body
}

fn sse(chunks: &[Value]) -> String {
    let mut body: String = chunks
        .iter()
        .map(|value| format!("data: {value}\n\n"))
        .collect();
    body.push_str("data: [DONE]\n\n");
    body
}

fn request() -> LlmRequest {
    LlmRequest {
        system: String::new(),
        messages: vec![Message::User("hello".into())],
        user_images: Default::default(),
        tools: vec![],
        disable_tool_calls: false,
    }
}

#[tokio::test]
async fn streams_text_reasoning_and_usage_across_split_sse_lines() {
    let body = concat!(
        ": keepalive\r\n\r\n",
        "event: ping\n",
        "data: ping\n",
        "\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning\":\"Think \"}}]}\r\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"first\",\"content\":\"A🙂\"}}]}\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"B\"}}]}\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":17,\"completion_tokens\":8}}\n",
        "data: [DONE]\n",
        "data: literal invalid garbage after DONE\n",
    );
    let split = body.find('🙂').unwrap() + 2;
    let mock = Mock::start(vec![chunked(
        &[
            &body.as_bytes()[..14],
            &body.as_bytes()[14..split],
            &body.as_bytes()[split..],
        ],
        true,
    )])
    .await;
    let model = OpenAiModel::new(mock.config()).unwrap();
    let mut deltas = Vec::new();
    let result = model
        .complete(&request(), &mut |delta| deltas.push(delta))
        .await
        .unwrap();
    assert_eq!(
        deltas,
        vec![
            Delta::Reasoning("Think ".into()),
            Delta::Text("A🙂".into()),
            Delta::Reasoning("first".into()),
            Delta::Text("B".into())
        ]
    );
    assert_eq!(result.message.content, "A🙂B");
    assert_eq!(
        result.message.provider_data,
        Some(json!({"reasoning_content": "Think first"}))
    );
    assert_eq!(
        result.usage,
        Usage {
            input_tokens: 17,
            output_tokens: 8
        }
    );
    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests[0].line, "POST /v1/chat/completions HTTP/1.1");
    assert!(!requests[0].headers.contains_key("authorization"));
    assert_eq!(
        requests[0].body,
        json!({"model": "unit-model", "messages": [{"role":"user","content":"hello"}], "stream":true,"stream_options":{"include_usage":true}})
    );
}

#[tokio::test]
async fn assembles_interleaved_tool_calls_with_empty_and_raw_arguments() {
    let body = sse(&[
        json!({"choices":[{"delta":{"tool_calls":[{"index": 2, "function":{"name":"empty","arguments":"  "}}, {"index":1,"id":"raw-id","function":{"name":"raw","arguments":"{"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"object-id","function":{"name":"object","arguments":"{\"va"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"l\": "}}, {"index":1,"function":{"arguments":"broken"}}, {"index":2,"function":{"arguments":"\t"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"[1, "}}, {"index":3,"function":{"name":"absent"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"2]}"}}]}}]}),
    ]);
    let mock = Mock::start(vec![plain("200 OK", "", &body)]).await;
    let model = OpenAiModel::new(mock.config()).unwrap();
    let result = model.complete(&request(), &mut |_| {}).await.unwrap();
    assert_eq!(
        result.message.tool_calls,
        vec![
            ToolCall {
                id: "object-id".into(),
                name: "object".into(),
                arguments: json!({"val":[1,2]})
            },
            ToolCall {
                id: "raw-id".into(),
                name: "raw".into(),
                arguments: json!("{broken")
            },
            ToolCall {
                id: "call_2".into(),
                name: "empty".into(),
                arguments: json!({})
            },
            ToolCall {
                id: "call_3".into(),
                name: "absent".into(),
                arguments: json!({})
            },
        ]
    );
    assert!(result.message.provider_data.is_none());
}

#[tokio::test]
async fn maps_chat_history_tools_extra_and_optional_reasoning_echo() {
    let body = sse(&[
        json!({"choices":[{"delta":{"reasoning_content":"plan","tool_calls":[
            {"index":0,"id":"one","function":{"name":"lookup","arguments":"{\"x\":1}"}},
            {"index":1,"id":"two","function":{"name":"lookup","arguments":"invalid{"}}
        ]}}]}),
    ]);
    let done = plain("200 OK", "", "data: [DONE]\n");
    let mock = Mock::start(vec![plain("200 OK", "", &body), done.clone(), done]).await;
    let first = OpenAiModel::new(mock.config())
        .unwrap()
        .complete(&request(), &mut |_| {})
        .await
        .unwrap();
    let request = LlmRequest {
        system: "persona".into(),
        messages: vec![
            Message::System("more guidance".into()),
            Message::User("please look it up".into()),
            Message::Assistant(first.message),
            Message::Tool(ToolResult {
                call_id: "one".into(),
                name: "lookup".into(),
                content: "answer".into(),
                is_error: false,
                images: Vec::new(),
            }),
            Message::Tool(ToolResult {
                call_id: "two".into(),
                name: "lookup".into(),
                content: "bad input".into(),
                is_error: true,
                images: Vec::new(),
            }),
            Message::Assistant(AssistantMessage {
                content: "plain assistant".into(),
                ..Default::default()
            }),
        ],
        user_images: Default::default(),
        tools: vec![ToolSpec {
            name: "lookup".into(),
            description: "Find it".into(),
            parameters: json!({"type":"object"}),
        }],
        disable_tool_calls: false,
    };
    for echo_reasoning in [false, true] {
        let mut config = mock.config();
        config.api_key = Some("test-key".into());
        config.echo_reasoning = echo_reasoning;
        config.extra = json!({"temperature":0.4,"stream_options":{"include_usage":false},"provider":{"route":"test"}}).as_object().unwrap().clone();
        OpenAiModel::new(config)
            .unwrap()
            .complete(&request, &mut |_| {})
            .await
            .unwrap();
    }
    let log = mock.requests.lock().unwrap();
    let mut expected = json!({
        "model":"unit-model","stream":true,"stream_options":{"include_usage":false},"temperature":0.4,"provider":{"route":"test"},
        "messages":[
            {"role":"system","content":"persona"}, {"role":"system","content":"more guidance"},
            {"role":"user","content":"please look it up"},
            {"role":"assistant","content":null,"tool_calls":[
                {"id":"one","type":"function","function":{"name":"lookup","arguments":"{\"x\":1}"}},
                {"id":"two","type":"function","function":{"name":"lookup","arguments":"invalid{"}}
            ]},
            {"role":"tool","tool_call_id":"one","content":"answer"}, {"role":"tool","tool_call_id":"two","content":"bad input"},
            {"role":"assistant","content":"plain assistant"}
        ],
        "tools":[{"type":"function","function":{"name":"lookup","description":"Find it","parameters":{"type":"object"}}}]
    });
    assert_eq!(log[1].body, expected);
    assert_eq!(log[2].headers["authorization"], "Bearer test-key");
    expected["messages"][3]["reasoning_content"] = json!("plan");
    assert_eq!(log[2].body, expected);
}

#[tokio::test]
async fn places_tool_images_after_the_block_and_folds_an_adjacent_user_turn() {
    let tool = |id: &str, images: &[(&str, &str)]| {
        Message::Tool(ToolResult {
            call_id: id.into(),
            name: "screenshot".into(),
            content: format!("Result {id}"),
            is_error: false,
            images: images
                .iter()
                .map(|(mime, data)| Image {
                    mime_type: (*mime).into(),
                    data: (*data).into(),
                })
                .collect(),
        })
    };
    let tool_json = |id: &str| {
        json!({
            "role": "tool", "tool_call_id": id, "content": format!("Result {id}"),
        })
    };
    let first = json!({"type":"text","text":"Image from tool screenshot (one):"});
    let jpeg = json!({"type":"image_url","image_url":{"url":"data:image/jpeg;base64,YQ=="}});
    let first_parts = json!({"role":"user","content":[first, jpeg]});
    let assistant = Message::Assistant(AssistantMessage {
        content: "observed".into(),
        ..Default::default()
    });
    let cases = [
        (
            vec![tool("one", &[("image/jpeg", "YQ==")])],
            json!([tool_json("one"), first_parts]),
        ),
        (
            vec![
                tool("one", &[("image/jpeg", "YQ==")]),
                tool("two", &[]),
                tool("three", &[("image/png", "Yg=="), ("image/jpeg", "Yw==")]),
                tool("four", &[]),
            ],
            json!([tool_json("one"), tool_json("two"), tool_json("three"), tool_json("four"),
                {"role":"user","content":[first, jpeg,
                    {"type":"text","text":"Image from tool screenshot (three):"},
                    {"type":"image_url","image_url":{"url":"data:image/png;base64,Yg=="}},
                    {"type":"text","text":"Image from tool screenshot (three):"},
                    {"type":"image_url","image_url":{"url":"data:image/jpeg;base64,Yw=="}}
                ]}
            ]),
        ),
        (
            vec![
                tool("one", &[("image/jpeg", "YQ==")]),
                Message::User("next".into()),
            ],
            json!([tool_json("one"), {"role":"user","content":[first,jpeg,{"type":"text","text":"next"}]}]),
        ),
        (
            vec![tool("one", &[("image/jpeg", "YQ==")]), assistant],
            json!([tool_json("one"), first_parts, {"role":"assistant","content":"observed"}]),
        ),
        (
            vec![
                tool("one", &[("image/jpeg", "YQ==")]),
                Message::System("guidance".into()),
            ],
            json!([tool_json("one"), first_parts, {"role":"system","content":"guidance"}]),
        ),
        (
            vec![tool("one", &[]), Message::User("next".into())],
            json!([tool_json("one"), {"role":"user","content":"next"}]),
        ),
    ];
    let mock = Mock::start(vec![plain("200 OK", "", "data: [DONE]\n"); cases.len()]).await;
    let model = OpenAiModel::new(mock.config()).unwrap();
    for (index, (messages, expected)) in cases.into_iter().enumerate() {
        let request = LlmRequest {
            system: String::new(),
            messages,
            user_images: Default::default(),
            tools: Vec::new(),
            disable_tool_calls: false,
        };
        model.complete(&request, &mut |_| {}).await.unwrap();
        assert_eq!(
            mock.requests.lock().unwrap()[index].body["messages"],
            expected
        );
    }
}

#[tokio::test]
async fn disabling_tool_calls_keeps_definitions_and_overrides_tool_choice() {
    let mock = Mock::start(vec![]).await;
    let model = OpenAiModel::new(mock.config()).unwrap();
    let mut config = mock.config();
    config.extra.insert("tool_choice".into(), json!("required"));
    let with_extra = OpenAiModel::new(config).unwrap();
    let with_tools = LlmRequest {
        tools: vec![ToolSpec {
            name: "lookup".into(),
            description: "Find it".into(),
            parameters: json!({"type": "object"}),
        }],
        ..request()
    };
    let disabled = LlmRequest {
        disable_tool_calls: true,
        ..with_tools.clone()
    };
    let without_tools = LlmRequest {
        disable_tool_calls: true,
        ..request()
    };
    for (model, request) in [
        (&model, &with_tools),
        (&model, &disabled),
        (&with_extra, &with_tools),
        (&with_extra, &disabled),
        (&model, &without_tools),
    ] {
        model.complete(request, &mut |_| {}).await.unwrap();
    }

    let log = mock.requests.lock().unwrap();
    assert_eq!(log.len(), 5);
    assert!(log[0].body.get("tool_choice").is_none());
    assert_eq!(log[0].body["tools"][0]["function"]["name"], "lookup");
    assert_eq!(log[1].body["tool_choice"], "none");
    assert_eq!(log[1].body["tools"], log[0].body["tools"]);
    assert_eq!(log[2].body["tool_choice"], "required");
    assert_eq!(log[3].body["tool_choice"], "none");
    assert!(log[4].body.get("tool_choice").is_none());
    assert!(log[4].body.get("tools").is_none());
}

#[test]
fn rejects_reserved_extras_at_construction() {
    for key in ["model", "messages", "tools", "stream"] {
        let mut config = OpenAiConfig {
            model: "example".into(),
            ..Default::default()
        };
        config.extra.insert(key.into(), Value::Null);
        let error = OpenAiModel::new(config).err().unwrap();
        assert!(error.to_string().contains(&format!("reserved key {key:?}")));
    }
}

#[tokio::test]
async fn retries_503_using_retry_after_and_succeeds() {
    let mock = Mock::start(vec![
        plain("503 Service Unavailable", "Retry-After: 0\r\n", "try again"),
        plain(
            "200 OK",
            "",
            &sse(&[json!({"choices":[{"delta":{"content":"recovered"}}]})]),
        ),
    ])
    .await;
    let model = OpenAiModel::new(mock.config()).unwrap();
    let result = model.complete(&request(), &mut |_| {}).await.unwrap();
    assert_eq!(result.message.content, "recovered");
    let log = mock.requests.lock().unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].body, log[1].body);
}

#[tokio::test]
async fn idle_timeout_before_the_first_body_bytes_is_retried() {
    let stream = sse(&[json!({"choices":[{"delta":{"content":"recovered"}}]})]);
    let mock = Mock::with_first_body_delay(
        vec![plain("200 OK", "", &stream), plain("200 OK", "", &stream)],
        Some(Duration::from_millis(750)),
    )
    .await;
    let mut config = mock.config();
    config.read_timeout = Duration::from_millis(250);
    let model = OpenAiModel::new(config).unwrap();
    let mut deltas = Vec::new();
    let response = model
        .complete(&request(), &mut |delta| deltas.push(delta))
        .await
        .unwrap();
    assert_eq!(response.message.content, "recovered");
    assert_eq!(deltas, [Delta::Text("recovered".into())]);
    assert_eq!(mock.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn returns_400_body_with_truncation_and_no_retry() {
    let body = format!("invalid request test-key {} clipped", "🙂".repeat(800));
    let mock = Mock::start(vec![plain("400 Bad Request", "", &body)]).await;
    let mut config = mock.config();
    config.api_key = Some("test-key".into());
    let model = OpenAiModel::new(config).unwrap();
    let error = model
        .complete(&request(), &mut |_| {})
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("400 Bad Request: invalid request [redacted]"));
    assert!(error.len() < 2100 && !error.contains("clipped") && !error.contains("test-key"));
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn returns_stream_error_without_retrying() {
    let body = sse(&[
        json!({"choices":[{"delta":{"content":"partial"}}]}),
        json!({"error":{"message":"temporarily broken"}}),
    ]);
    let mock = Mock::start(vec![plain("200 OK", "", &body)]).await;
    let model = OpenAiModel::new(mock.config()).unwrap();
    let mut deltas = Vec::new();
    let error = model
        .complete(&request(), &mut |delta| deltas.push(delta))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("temporarily broken"));
    assert_eq!(deltas, [Delta::Text("partial".into())]);
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn interrupted_body_is_never_retried() {
    let mock = Mock::start(vec![chunked(
        &[b"data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n"],
        false,
    )])
    .await;
    let model = OpenAiModel::new(mock.config()).unwrap();
    let mut deltas = Vec::new();
    assert!(
        model
            .complete(&request(), &mut |delta| deltas.push(delta))
            .await
            .is_err()
    );
    assert_eq!(deltas, [Delta::Text("partial".into())]);
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
}
