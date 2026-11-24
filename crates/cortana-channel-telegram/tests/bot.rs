use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use cortana_channel_telegram::{Client, Handler, Incoming, TelegramConfig, run};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    sync::{Notify, mpsc, oneshot},
    task::{JoinHandle, JoinSet},
    time,
};

const TOKEN: &str = "123:offline-fake";
const BOT_ID: i64 = 900;

#[derive(Clone)]
struct Call {
    method: String,
    body: Value,
    at: Instant,
}

struct Reply {
    status: &'static str,
    body: Value,
    delay: Duration,
}

fn ok(result: Value) -> Reply {
    reply("200 OK", json!({"ok":true,"result":result}))
}

fn reply(status: &'static str, body: Value) -> Reply {
    Reply {
        status,
        body,
        delay: Duration::ZERO,
    }
}

fn normal(call: &Call, updates: &[Value]) -> Reply {
    match call.method.as_str() {
        "getMe" => ok(json!({"id":BOT_ID, "username":"Cortana_Bot"})),
        "getUpdates" if call.body["offset"] == 0 => ok(json!(updates)),
        "getUpdates" => Reply {
            delay: Duration::from_millis(100),
            ..ok(json!([]))
        },
        "sendMessage" => ok(json!({"message_id":20})),
        "sendChatAction" => ok(json!(true)),
        method => panic!("unexpected Bot API method {method}"),
    }
}

struct Mock {
    base: String,
    calls: Arc<Mutex<Vec<Call>>>,
    server: JoinHandle<()>,
}

impl Mock {
    async fn start(respond: impl Fn(&Call, usize) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let calls = Arc::new(Mutex::new(Vec::<Call>::new()));
        let log = calls.clone();
        let respond = Arc::new(respond);
        let server = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                let (mut stream, _) = tokio::select! {
                    stream = listener.accept() => stream.unwrap(),
                    Some(joined) = connections.join_next() => { joined.unwrap(); continue; }
                };
                let log = log.clone();
                let respond = respond.clone();
                connections.spawn(async move {
                    let mut reader = BufReader::new(&mut stream);
                    let mut request = String::new();
                    if reader.read_line(&mut request).await.unwrap() == 0 { return; }
                    let path = request.split_whitespace().nth(1).unwrap();
                    let method = path.strip_prefix(&format!("/bot{TOKEN}/")).unwrap().to_owned();
                    let mut len = 0;
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).await.unwrap();
                        if header.trim().is_empty() { break; }
                        let (name, value) = header.split_once(':').unwrap();
                        if name.eq_ignore_ascii_case("content-length") { len = value.trim().parse().unwrap(); }
                    }
                    let mut body = vec![0; len];
                    reader.read_exact(&mut body).await.unwrap();
                    let call = Call {
                        method,
                        body: serde_json::from_slice(&body).unwrap(),
                        at: Instant::now(),
                    };
                    let index = {
                        let mut log = log.lock().unwrap();
                        let index = log.iter().filter(|prev| prev.method == call.method).count();
                        log.push(call.clone());
                        index
                    };
                    let reply = respond(&call, index);
                    if !reply.delay.is_zero() { time::sleep(reply.delay).await; }
                    let body = reply.body.to_string();
                    let response = format!("HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", reply.status, body.len());
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        Self {
            base,
            calls,
            server,
        }
    }

    fn config(&self, users: impl IntoIterator<Item = i64>) -> TelegramConfig {
        let mut config = TelegramConfig::new(TOKEN, users.into_iter().collect::<HashSet<_>>());
        config.api_base = self.base.clone();
        config
    }

    fn calls(&self, method: &str) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.method == method)
            .cloned()
            .collect()
    }

    async fn wait_for(&self, method: &str, count: usize) -> Vec<Call> {
        time::timeout(Duration::from_secs(8), async {
            loop {
                let calls = self.calls(method);
                if calls.len() >= count {
                    return calls;
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap()
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.server.abort();
    }
}

struct Running {
    stop: oneshot::Sender<()>,
    task: JoinHandle<Result<(), Box<dyn std::error::Error + Send + Sync>>>,
}

impl Running {
    fn start(config: TelegramConfig, handler: Arc<dyn Handler>) -> Self {
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(run(config, handler, async {
            let _ = stopped.await;
        }));
        Self { stop, task }
    }

    async fn stop(self) {
        self.stop.send(()).unwrap();
        time::timeout(Duration::from_secs(3), self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

fn update(id: i64, chat: i64, user: i64, text: Option<&str>) -> Value {
    let kind = if chat > 0 { "private" } else { "supergroup" };
    json!({"update_id":id, "message": {
        "message_id":id+100, "chat":{"id":chat,"type":kind}, "from":{"id":user,"username":"owner"}, "text":text,
    }})
}

fn replying(id: i64, chat: i64, text: Option<&str>) -> Value {
    let mut update = update(id, chat, 1, text);
    update["message"]["reply_to_message"] = json!({"from":{"id":BOT_ID}});
    update
}

#[derive(Default)]
struct Recorder(Mutex<Vec<Incoming>>);

#[async_trait]
impl Handler for Recorder {
    async fn handle(&self, message: Incoming) -> Option<String> {
        let reply = format!("echo {}", message.text);
        self.0.lock().unwrap().push(message);
        Some(reply)
    }
}

#[tokio::test]
async fn advances_offset_and_applies_allowlist_and_private_notice() {
    let mock = Mock::start(|call, _| {
        normal(
            call,
            &[
                update(10, 9, 9, Some("hello")),
                update(11, -9, 9, Some("@cortana_bot hello")),
                update(12, 1, 1, Some("accepted")),
                json!({"update_id":13}),
            ],
        )
    })
    .await;
    let handler = Arc::new(Recorder::default());
    let running = Running::start(mock.config([1]), handler.clone());
    let polls = mock.wait_for("getUpdates", 2).await;
    let sent = mock.wait_for("sendMessage", 2).await;
    running.stop().await;
    assert_eq!(
        polls[0].body,
        json!({"offset":0,"timeout":30,"allowed_updates":["message"]})
    );
    assert_eq!(polls[1].body["offset"], 14);
    let denied = sent.iter().find(|call| call.body["chat_id"] == 9).unwrap();
    assert_eq!(
        denied.body,
        json!({"chat_id":9,"text":"Not authorized. Your Telegram user ID is 9."})
    );
    assert!(
        sent.iter()
            .any(|call| call.body == json!({"chat_id":1,"text":"echo accepted"}))
    );
    assert_eq!(mock.calls("sendMessage").len(), 2);
    let handled = handler.0.lock().unwrap();
    assert_eq!(
        handled.as_slice(),
        [Incoming {
            chat_id: 1,
            is_private: true,
            message_id: 112,
            user_id: 1,
            username: Some("owner".into()),
            text: "accepted".into()
        }]
    );
}

#[tokio::test]
async fn empty_allowlist_denies_every_user() {
    let mock = Mock::start(|call, _| normal(call, &[update(1, 1, 1, Some("hello"))])).await;
    let handler = Arc::new(Recorder::default());
    let running = Running::start(mock.config([]), handler.clone());
    let sent = mock.wait_for("sendMessage", 1).await;
    running.stop().await;
    assert_eq!(
        sent[0].body["text"],
        "Not authorized. Your Telegram user ID is 1."
    );
    assert!(handler.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn routes_only_addressed_group_text_and_normalizes_mentions_and_commands() {
    let mock = Mock::start(|call, _| {
        normal(
            call,
            &[
                update(10, -1, 1, Some("general chat")),
                update(11, -1, 1, Some("@CoRTaNA_bot hello")),
                replying(12, -1, Some("following up")),
                update(13, -1, 1, Some("/cmd")),
                update(14, -1, 1, Some("/cmd@Cortana_Bot detail")),
                update(15, -1, 1, Some("/cmd@someone_else")),
                update(16, -1, 1, Some("@cortana_bot_2 hello")),
                update(17, -1, 1, Some("one @cortana_bot two")),
                update(18, -1, 1, Some("owner@cortana_bot.example")),
            ],
        )
    })
    .await;
    let handler = Arc::new(Recorder::default());
    let running = Running::start(mock.config([1]), handler.clone());
    let sent = mock.wait_for("sendMessage", 5).await;
    running.stop().await;
    let handled = handler.0.lock().unwrap();
    assert_eq!(
        handled
            .iter()
            .map(|message| message.text.as_str())
            .collect::<Vec<_>>(),
        ["hello", "following up", "/cmd", "/cmd detail", "one two"]
    );
    assert_eq!(mock.calls("sendMessage").len(), 5);
    for (call, message) in sent.iter().zip(handled.iter()) {
        assert!(!message.is_private);
        assert_eq!(
            call.body,
            json!({"text":format!("echo {}",message.text),"chat_id":-1,"reply_parameters": {
                "message_id":message.message_id, "allow_sending_without_reply":true
            }})
        );
    }
}

#[tokio::test]
async fn sends_notice_for_addressed_non_text_only() {
    let mut caption = update(4, -2, 1, None);
    caption["message"]["caption"] = json!("@cortana_bot photo");
    let updates = [
        update(1, 1, 1, None),
        update(2, -1, 1, None),
        replying(3, -1, None),
        caption,
    ];
    let mock = Mock::start(move |call, _| normal(call, &updates)).await;
    let handler = Arc::new(Recorder::default());
    let running = Running::start(mock.config([1]), handler.clone());
    let sent = mock.wait_for("sendMessage", 3).await;
    running.stop().await;
    assert!(handler.0.lock().unwrap().is_empty());
    assert_eq!(mock.calls("sendMessage").len(), 3);
    assert!(
        sent.iter()
            .all(|call| call.body["text"] == "Only text messages are supported for now.")
    );
    let group = sent.iter().find(|call| call.body["chat_id"] == -1).unwrap();
    assert_eq!(group.body["reply_parameters"]["message_id"], 103);
}

struct Fixed(String);

#[async_trait]
impl Handler for Fixed {
    async fn handle(&self, _: Incoming) -> Option<String> {
        Some(self.0.clone())
    }
}

#[tokio::test]
async fn splits_plain_text_at_last_newline_and_utf16_boundaries() {
    let mock = Mock::start(|call, _| normal(call, &[update(1, -1, 1, Some("/long"))])).await;
    let text = format!("{}\n{}é", "x".repeat(4089), "🙂".repeat(2100));
    let running = Running::start(mock.config([1]), Arc::new(Fixed(text.clone())));
    let calls = mock.wait_for("sendMessage", 3).await;
    running.stop().await;
    let chunks: Vec<_> = calls
        .iter()
        .map(|call| call.body["text"].as_str().unwrap())
        .collect();
    assert_eq!(chunks.concat(), text);
    assert!(chunks[0].ends_with('\n'));
    assert_eq!(
        chunks
            .iter()
            .map(|chunk| chunk.encode_utf16().count())
            .collect::<Vec<_>>(),
        [4090, 4096, 105]
    );
    assert!(
        calls
            .iter()
            .all(|call| call.body.get("parse_mode").is_none()
                && call.body["reply_parameters"]["message_id"] == 101)
    );
}

#[tokio::test]
async fn outbound_client_sends_plain_text_chunks_without_polling() {
    let mock = Mock::start(|call, _| {
        assert_eq!(call.method, "sendMessage");
        ok(json!({"message_id": 20}))
    })
    .await;
    let client = Client::new(&mock.config([])).unwrap();
    let first = format!("{}\n", "x".repeat(4089));
    let second = "🙂".repeat(2048);
    client
        .send(-123, &format!("{first}{second}end"))
        .await
        .unwrap();
    client.send(-123, "").await.unwrap();
    let calls = mock.calls("sendMessage");
    assert_eq!(
        calls.iter().map(|call| &call.body).collect::<Vec<_>>(),
        [
            &json!({"chat_id": -123, "text": first}),
            &json!({"chat_id": -123, "text": second}),
            &json!({"chat_id": -123, "text": "end"}),
        ]
    );
}

struct Gated {
    started: mpsc::UnboundedSender<String>,
    release: Notify,
}

#[async_trait]
impl Handler for Gated {
    async fn handle(&self, message: Incoming) -> Option<String> {
        self.started.send(message.text.clone()).unwrap();
        if message.text == "first" {
            self.release.notified().await;
        }
        Some(message.text)
    }
}

#[tokio::test]
async fn one_chat_runs_serially_while_another_replies_and_typing_is_sent() {
    let mock = Mock::start(|call, _| {
        normal(
            call,
            &[
                update(10, 1, 1, Some("first")),
                update(11, 1, 1, Some("second")),
                update(12, 2, 1, Some("other")),
            ],
        )
    })
    .await;
    let (started, mut events) = mpsc::unbounded_channel();
    let gated = Arc::new(Gated {
        started,
        release: Notify::new(),
    });
    let running = Running::start(mock.config([1]), gated.clone());
    let replies = mock.wait_for("sendMessage", 1).await;
    assert_eq!(replies[0].body["text"], "other");
    let typing = mock.wait_for("sendChatAction", 1).await;
    assert_eq!(typing[0].body, json!({"chat_id":1,"action":"typing"}));
    let mut started = [events.try_recv().unwrap(), events.try_recv().unwrap()];
    started.sort();
    assert_eq!(started, ["first", "other"]);
    assert!(events.try_recv().is_err());
    gated.release.notify_one();
    let replies = mock.wait_for("sendMessage", 3).await;
    running.stop().await;
    assert_eq!(events.try_recv().unwrap(), "second");
    assert_eq!(replies[1].body["text"], "first");
    assert_eq!(replies[2].body["text"], "second");
}

#[tokio::test]
async fn honors_429_retry_after_and_preserves_the_request() {
    let mock = Mock::start(|call, index| {
        if call.method == "sendMessage" && index == 0 {
            reply("429 Too Many Requests", json!({"ok":false,"description":"slow down","error_code":429,"parameters":{"retry_after":1}}))
        } else { normal(call, &[update(5, 1, 1, Some("hello"))]) }
    }).await;
    let running = Running::start(mock.config([1]), Arc::new(Recorder::default()));
    let calls = mock.wait_for("sendMessage", 2).await;
    running.stop().await;
    assert_eq!(calls[0].body, calls[1].body);
    assert!(calls[1].at.duration_since(calls[0].at) >= Duration::from_millis(975));
}

#[tokio::test]
async fn polling_recovers_from_conflict_with_backoff() {
    let mock = Mock::start(|call, index| {
        if call.method == "getUpdates" && index == 0 {
            reply(
                "409 Conflict",
                json!({"ok":false,"error_code":409,"description":"conflicting poll"}),
            )
        } else {
            normal(call, &[update(1, 1, 1, Some("after conflict"))])
        }
    })
    .await;
    let running = Running::start(mock.config([1]), Arc::new(Recorder::default()));
    let sent = mock.wait_for("sendMessage", 1).await;
    running.stop().await;
    assert_eq!(sent[0].body["text"], "echo after conflict");
    let polls = mock.calls("getUpdates");
    assert!(polls[1].at.duration_since(polls[0].at) >= Duration::from_millis(975));
}

#[tokio::test]
async fn reports_bot_api_description_without_leaking_token_and_bounds_retries() {
    let mock = Mock::start(|_, _| {
        reply(
            "429 Too Many Requests",
            json!({
                "ok":false,"description":format!("rejected {TOKEN}"),"parameters":{"retry_after":0}
            }),
        )
    })
    .await;
    let error = run(
        mock.config([]),
        Arc::new(Recorder::default()),
        std::future::pending(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("429") && error.contains("rejected [redacted]") && !error.contains(TOKEN)
    );
    assert_eq!(mock.calls("getMe").len(), 3);
}
