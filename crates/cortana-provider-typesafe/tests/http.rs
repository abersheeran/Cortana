use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use cortana_core::{
    Agent, AssistantMessage, BoxError, Delta, EntryKind, LlmRequest, LlmResponse, Message, Model,
    RunOptions, ToolResult, ToolSpec, Usage,
};
use cortana_provider_typesafe::{TypeSafeConfig, TypeSafeModel};
use cortana_topic::Topic;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
    time::Instant,
};

struct Request {
    line: String,
    headers: HashMap<String, String>,
    body: Value,
    at: Instant,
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
                    at: Instant::now(),
                });
                let reply = replies
                    .pop_front()
                    .unwrap_or_else(|| plain("400 Bad Request", "", "unexpected request"));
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

    fn config(&self) -> TypeSafeConfig {
        TypeSafeConfig {
            base_url: self.base_url.clone(),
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

fn json_reply(body: Value) -> Vec<u8> {
    plain(
        "200 OK",
        "Content-Type: application/json\r\n",
        &body.to_string(),
    )
}

fn choice_response(choice: &str) -> Value {
    json!({
        "model": "jev-1.14.0",
        "answers": {
            "decision": {
                "type": "choice",
                "choice": choice,
                "confidence": 0.91,
                "probabilities": {"continue": 0.09, "new": 0.91},
            }
        },
        "usage": {"input_tokens": 120, "output_tokens": 5},
    })
}

fn request() -> LlmRequest {
    LlmRequest {
        system: String::new(),
        messages: vec![Message::User("New question".into())],
        user_images: Default::default(),
        tools: vec![],
        disable_tool_calls: false,
    }
}

#[tokio::test]
async fn maps_the_request_and_emits_the_choice_with_metadata_and_usage() {
    let mock = Mock::start(vec![json_reply(choice_response("new"))]).await;
    let model = TypeSafeModel::new(TypeSafeConfig {
        api_key: Some("test-key".into()),
        ..mock.config()
    })
    .unwrap();
    let request = LlmRequest {
        system: " Classify the topic. ".into(),
        ..request()
    };
    let mut deltas = Vec::new();
    let response = model
        .complete(&request, &mut |delta| deltas.push(delta))
        .await
        .unwrap();
    assert_eq!(response.message.content, "new");
    assert!(response.message.tool_calls.is_empty());
    assert_eq!(deltas, [Delta::Text("new".into())]);
    assert_eq!(
        response.message.provider_data,
        Some(json!({
            "model": "jev-1.14.0",
            "confidence": 0.91,
            "probabilities": {"continue": 0.09, "new": 0.91},
        }))
    );
    assert_eq!(
        response.usage,
        Usage {
            input_tokens: 120,
            output_tokens: 5,
        }
    );

    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].line, "POST /v1/systemone HTTP/1.1");
    assert_eq!(requests[0].headers["accept"], "application/json");
    assert_eq!(requests[0].headers["content-type"], "application/json");
    assert_eq!(requests[0].headers["authorization"], "Bearer test-key");
    assert_eq!(
        requests[0].body,
        json!({
            "model": "jev-latest",
            "state": "New question",
            "questions": {
                "decision": {
                    "type": "choice",
                    "instructions": " Classify the topic. ",
                    "criteria": {
                        "continue": "The new message continues or follows up on the current topic.",
                        "new": "The new message starts a new, unrelated topic.",
                    },
                }
            },
        })
    );
}

#[tokio::test]
async fn joins_messages_in_order_and_omits_blank_instructions() {
    let mut reply = choice_response("follow-up");
    reply["answers"]["decision"]["probabilities"] = json!({"follow-up": 0.91, "other": 0.09});
    let mock = Mock::start(vec![json_reply(reply)]).await;
    let model = TypeSafeModel::new(TypeSafeConfig {
        base_url: format!("{}/proxy/systemone/", mock.base_url),
        model: "jev-pinned".into(),
        criteria: [
            ("follow-up".into(), "Follow-up question".into()),
            ("other".into(), "Other question".into()),
        ]
        .into(),
        ..mock.config()
    })
    .unwrap();
    let request = LlmRequest {
        system: " \n\t".into(),
        messages: vec![
            Message::System("Background".into()),
            Message::User("Question".into()),
            Message::Assistant(AssistantMessage {
                content: "Let me look that up.".into(),
                ..Default::default()
            }),
            Message::Tool(ToolResult {
                call_id: "call-1".into(),
                name: "lookup".into(),
                content: "Found it.".into(),
                is_error: false,
                images: Vec::new(),
            }),
        ],
        user_images: Default::default(),
        tools: vec![],
        disable_tool_calls: false,
    };
    let response = model.complete(&request, &mut |_| {}).await.unwrap();
    assert_eq!(response.message.content, "follow-up");
    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests[0].line, "POST /proxy/systemone HTTP/1.1");
    assert!(!requests[0].headers.contains_key("authorization"));
    assert_eq!(
        requests[0].body,
        json!({
            "model": "jev-pinned",
            "state": "System: Background\nUser: Question\nAssistant: Let me look that up.\nTool lookup: Found it.",
            "questions": {
                "decision": {
                    "type": "choice",
                    "criteria": {"follow-up": "Follow-up question", "other": "Other question"},
                }
            },
        })
    );
}

#[tokio::test]
async fn retries_transient_statuses_and_honors_retry_after() {
    let mock = Mock::start(vec![
        plain(
            "429 Too Many Requests",
            "Retry-After: 2\r\n",
            "rate limited",
        ),
        plain("529 Overloaded", "Retry-After: 0\r\n", "overloaded"),
        plain("503 Service Unavailable", "Retry-After: 0\r\n", "busy"),
        plain("408 Request Timeout", "Retry-After: 0\r\n", "timeout"),
        json_reply(choice_response("new")),
    ])
    .await;
    let model = TypeSafeModel::new(TypeSafeConfig {
        max_retries: 4,
        ..mock.config()
    })
    .unwrap();
    let mut deltas = Vec::new();
    let result = model
        .complete(&request(), &mut |delta| deltas.push(delta))
        .await
        .unwrap();
    assert_eq!(result.message.content, "new");
    assert_eq!(deltas, [Delta::Text("new".into())]);
    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert!(requests[1].at.duration_since(requests[0].at) >= Duration::from_secs(2));
    for request in &requests[1..] {
        assert_eq!(request.body, requests[0].body);
    }
}

#[tokio::test]
async fn stops_after_the_configured_retry_limit() {
    let reply = plain("503 Service Unavailable", "Retry-After: 0\r\n", "busy");
    let mock = Mock::start(vec![reply; 3]).await;
    let model = TypeSafeModel::new(mock.config()).unwrap();
    let error = model.complete(&request(), &mut |_| {}).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "TypeSafe HTTP 503 Service Unavailable: busy"
    );
    assert_eq!(mock.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn retries_a_read_timeout_before_emitting_the_choice() {
    let reply = json_reply(choice_response("new"));
    let mock =
        Mock::with_first_body_delay(vec![reply.clone(), reply], Some(Duration::from_millis(750)))
            .await;
    let model = TypeSafeModel::new(TypeSafeConfig {
        read_timeout: Duration::from_millis(250),
        ..mock.config()
    })
    .unwrap();
    let mut deltas = Vec::new();
    let result = model
        .complete(&request(), &mut |delta| deltas.push(delta))
        .await
        .unwrap();
    assert_eq!(result.message.content, "new");
    assert_eq!(deltas, [Delta::Text("new".into())]);
    assert_eq!(mock.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn transport_errors_do_not_include_the_endpoint_url() {
    let mock = Mock::with_first_body_delay(
        vec![json_reply(choice_response("new"))],
        Some(Duration::from_millis(750)),
    )
    .await;
    let model = TypeSafeModel::new(TypeSafeConfig {
        base_url: format!("{}/private-path", mock.base_url),
        read_timeout: Duration::from_millis(250),
        max_retries: 0,
        ..mock.config()
    })
    .unwrap();
    let error = model.complete(&request(), &mut |_| {}).await.unwrap_err();
    let error = error.downcast_ref::<reqwest::Error>().unwrap();
    assert!(error.is_timeout());
    assert!(error.url().is_none());
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn does_not_retry_client_errors_and_redacts_bounded_error_bodies() {
    const API_KEY: &str = "test-key-🔑";
    let body = format!("invalid request {API_KEY} {} clipped", "🙂".repeat(800));
    for status in [
        "400 Bad Request",
        "401 Unauthorized",
        "404 Not Found",
        "413 Payload Too Large",
        "415 Unsupported Media Type",
        "422 Unprocessable Entity",
    ] {
        let mock = Mock::start(vec![plain(status, "", &body)]).await;
        let model = TypeSafeModel::new(TypeSafeConfig {
            api_key: Some(API_KEY.into()),
            ..mock.config()
        })
        .unwrap();
        let error = model
            .complete(&request(), &mut |_| {})
            .await
            .unwrap_err()
            .to_string();
        let code = reqwest::StatusCode::from_bytes(&status.as_bytes()[..3]).unwrap();
        let message = error
            .strip_prefix(&format!("TypeSafe HTTP {code}: "))
            .unwrap();
        assert!(message.starts_with("invalid request [redacted]"));
        assert!(message.ends_with('…'));
        assert!(message.len() <= 2048 && !message.contains("clipped"));
        assert!(!error.contains(API_KEY), "{error}");
        assert_eq!(mock.requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn does_not_follow_redirects() {
    let mock = Mock::start(vec![plain("302 Found", "Location: /other\r\n", "moved")]).await;
    let model = TypeSafeModel::new(mock.config()).unwrap();
    let error = model.complete(&request(), &mut |_| {}).await.unwrap_err();
    assert_eq!(error.to_string(), "TypeSafe HTTP 302 Found: moved");
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn rejects_tools_and_empty_state_before_sending_http() {
    let mock = Mock::start(vec![]).await;
    let model = TypeSafeModel::new(mock.config()).unwrap();
    let with_tools = LlmRequest {
        tools: vec![ToolSpec {
            name: "lookup".into(),
            description: "Find it".into(),
            parameters: json!({"type": "object"}),
        }],
        ..request()
    };
    let error = model.complete(&with_tools, &mut |_| {}).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "TypeSafe System One does not support tool calls"
    );

    for messages in [vec![], vec![Message::User(" \n\t".into())]] {
        let request = LlmRequest {
            messages,
            ..request()
        };
        let error = model.complete(&request, &mut |_| {}).await.unwrap_err();
        assert_eq!(error.to_string(), "TypeSafe state must be nonempty");
    }
    assert!(mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn rejects_non_choice_answers_and_choices_outside_criteria() {
    let mut non_choice = choice_response("new");
    non_choice["answers"]["decision"] = json!({"type": "text", "text": "new"});
    let mock = Mock::start(vec![
        json_reply(non_choice),
        json_reply(choice_response("unknown")),
    ])
    .await;
    let model = TypeSafeModel::new(mock.config()).unwrap();
    for expected in [
        "answers.decision.type must be \"choice\"",
        "answers.decision.choice is outside the configured criteria",
    ] {
        let error = model
            .complete(&request(), &mut |_| panic!("invalid choice emitted"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
    assert_eq!(mock.requests.lock().unwrap().len(), 2);
}

#[derive(Default)]
struct ChatModel(Mutex<Vec<LlmRequest>>);

#[async_trait]
impl Model for ChatModel {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        self.0.lock().unwrap().push(request.clone());
        Ok(LlmResponse {
            message: AssistantMessage {
                content: "Reply".into(),
                ..Default::default()
            },
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn typesafe_judge_starts_a_new_topic_via_the_agent_hook() {
    let mock = Mock::start(vec![json_reply(choice_response("new"))]).await;
    let chat = Arc::new(ChatModel::default());
    let agent = Agent::builder(chat.clone())
        .hook(
            Topic {
                judge: Arc::new(TypeSafeModel::new(mock.config()).unwrap()),
                summarizer: chat.clone(),
                context_tokens: 64_000,
            }
            .hook(),
        )
        .build();
    let tape = agent.tape("chat");
    agent
        .run(&tape, "First topic", RunOptions::default())
        .await
        .unwrap();
    assert!(mock.requests.lock().unwrap().is_empty());
    agent
        .run(&tape, "An unrelated question", RunOptions::default())
        .await
        .unwrap();

    let entries = tape.entries().await.unwrap();
    assert!(matches!(&entries[3].kind, EntryKind::Anchor { name, .. } if name == "topic"));
    assert_eq!(
        entries[4].kind,
        EntryKind::Message(Message::User("An unrelated question".into()))
    );
    let chat_requests = chat.0.lock().unwrap();
    assert!(
        matches!(&chat_requests[1].messages[..], [Message::User(note), Message::User(prompt)]
        if note.starts_with("[handoff: topic]\n") && prompt == "An unrelated question")
    );
    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let state = requests[0].body["state"].as_str().unwrap();
    assert!(state.contains("Owner: First topic"));
    assert!(state.ends_with("\nNew message:\nAn unrelated question"));
}
