use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use cortana_channel_telegram::{
    Button, Chat, Client, ConflictPolicy, Handler, Incoming, MediaKind, PollError, PollStatus,
    Prompt, Reply as PromptReply, TelegramConfig, escape_html, run,
};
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
        "sendChatAction" | "setMessageReaction" => ok(json!(true)),
        "answerCallbackQuery" | "editMessageReplyMarkup" | "editMessageText" => ok(json!(true)),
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
    task: JoinHandle<Result<(), PollError>>,
}

impl Running {
    fn start(config: TelegramConfig, handler: Arc<dyn Handler>) -> Self {
        Self::with_client(Client::new(&config).unwrap(), handler)
    }

    fn with_client(client: Client, handler: Arc<dyn Handler>) -> Self {
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(run(
            client,
            handler,
            ConflictPolicy::Standalone,
            |_| async {},
            async {
                let _ = stopped.await;
            },
        ));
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
    update["message"]["reply_to_message"] = json!({"message_id":99,"from":{"id":BOT_ID}});
    update
}

#[derive(Default)]
struct Recorder(Mutex<Vec<Incoming>>);

#[async_trait]
impl Handler for Recorder {
    async fn handle(&self, message: Incoming, _: Chat) -> Option<String> {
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
        json!({"offset":0,"timeout":30,"allowed_updates":["message","callback_query"]})
    );
    assert_eq!(polls[1].body["offset"], 14);
    let denied = sent.iter().find(|call| call.body["chat_id"] == 9).unwrap();
    assert_eq!(
        denied.body,
        json!({"chat_id":9,"text":"Not authorized. Your Telegram user ID is 9.","parse_mode":"HTML"})
    );
    assert!(
        sent.iter().any(
            |call| call.body == json!({"chat_id":1,"text":"echo accepted","parse_mode":"HTML"})
        )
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
            text: "accepted".into(),
            attachments: Vec::new(),
            reply_to: None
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

fn media(id: i64, chat: i64, field: &str, data: Value, caption: Option<&str>) -> Value {
    let mut update = update(id, chat, 1, None);
    update["message"][field] = data;
    update["message"]["caption"] = json!(caption);
    update
}

fn file(id: &str) -> Value {
    json!({"file_id": id, "file_unique_id": format!("unique-{id}")})
}

#[tokio::test]
async fn accepts_all_media_and_picks_one_photo_or_animation() {
    let mock = Mock::start(|call, _| {
        let mut album_photo = media(1, 1, "photo", json!([
            {"file_id":"large","file_unique_id":"p1","width":200,"height":200,"file_size":1000},
            {"file_id":"large-best","file_unique_id":"p2","width":200,"height":200,"file_size":1500},
            {"file_id":"small","file_unique_id":"p3","width":20,"height":25,"file_size":2000},
        ]), None);
        album_photo["message"]["document"] = file("duplicate");
        let mut animation = media(2, 1, "animation", file("animation"), Some("GIF"));
        animation["message"]["document"] = file("animation-as-document");
        let mut update = vec![album_photo, animation];
        for (index, kind) in ["document", "video", "video_note", "audio", "voice", "sticker"].into_iter().enumerate() {
            let mut data = file(kind);
            data["file_size"] = json!(1200);
            match kind {
                "document" => {
                    data["file_name"] = json!("notes.txt");
                    data["mime_type"] = json!("text/plain");
                }
                "video_note" => {
                    data["length"] = json!(256);
                    data["duration"] = json!(9);
                }
                "sticker" => data["emoji"] = json!("❤️"),
                _ => (),
            }
            update.push(media(index as i64 + 3, 1, kind, data, None));
        }
        update.push(media(9, 1, "photo", json!([file("first"), file("last")]), None));
        normal(call, &update)
    }).await;
    let handler = Arc::new(Recorder::default());
    let running = Running::start(mock.config([1]), handler.clone());
    mock.wait_for("sendMessage", 9).await;
    running.stop().await;
    let received = handler.0.lock().unwrap();
    assert_eq!(
        received
            .iter()
            .map(|msg| {
                assert_eq!(msg.attachments.len(), 1);
                msg.attachments[0].kind
            })
            .collect::<Vec<_>>(),
        [
            MediaKind::Photo,
            MediaKind::Animation,
            MediaKind::Document,
            MediaKind::Video,
            MediaKind::VideoNote,
            MediaKind::Audio,
            MediaKind::Voice,
            MediaKind::Sticker,
            MediaKind::Photo,
        ]
    );
    assert_eq!(received[0].attachments[0].file_id, "large-best");
    assert_eq!(received[0].attachments[0].file_unique_id, "p2");
    assert_eq!(received[0].attachments[0].file_size, Some(1500));
    assert_eq!(received[0].text, "");
    assert_eq!(received[1].text, "GIF");
    assert_eq!(received[1].attachments[0].file_id, "animation");
    assert_eq!(
        received[2].attachments[0].file_name.as_deref(),
        Some("notes.txt")
    );
    assert_eq!(
        received[2].attachments[0].mime_type.as_deref(),
        Some("text/plain")
    );
    let video_note = &received[4].attachments[0];
    assert_eq!(
        (video_note.width, video_note.height, video_note.duration),
        (Some(256), Some(256), Some(9))
    );
    assert_eq!(received[7].attachments[0].emoji.as_deref(), Some("❤️"));
    assert_eq!(received[8].attachments[0].file_id, "last");
}

fn album(id: i64, chat: i64, group: &str, caption: Option<&str>) -> Value {
    let mut incoming = media(id, chat, "document", file(&format!("file-{id}")), caption);
    incoming["message"]["media_group_id"] = json!(group);
    incoming
}

#[tokio::test]
async fn aggregates_private_and_addressed_group_albums_across_polls() {
    let mock = Mock::start(
        |call, _| match (call.method.as_str(), call.body["offset"].as_i64()) {
            ("getUpdates", Some(0)) => ok(json!([
                album(1, 1, "album", Some("first caption")),
                album(2, -2, "album", Some("group first")),
                album(3, -2, "ignored", None),
                media(4, -2, "document", file("ignored"), Some("/bare")),
                update(5, 1, 1, Some("immediate")),
            ])),
            ("getUpdates", Some(6)) => Reply {
                delay: Duration::from_millis(80),
                ..ok(json!([
                    album(6, 1, "album", Some("second caption")),
                    album(7, -2, "album", Some("@Cortana_Bot group second")),
                    album(8, -2, "ignored", None),
                ]))
            },
            _ => normal(call, &[]),
        },
    )
    .await;
    let handler = Arc::new(Recorder::default());
    let running = Running::start(mock.config([1]), handler.clone());
    let sent = mock.wait_for("sendMessage", 3).await;
    running.stop().await;
    assert_eq!(sent[0].body["text"], "echo immediate");
    assert!(sent[1].at.duration_since(sent[0].at) >= Duration::from_millis(500));
    let received = handler.0.lock().unwrap();
    assert_eq!(received.len(), 3);
    for (chat, id, text, files) in [
        (
            1,
            101,
            "first caption\n\nsecond caption",
            ["file-1", "file-6"],
        ),
        (-2, 102, "group first\n\ngroup second", ["file-2", "file-7"]),
    ] {
        let message = received
            .iter()
            .find(|message| message.message_id == id)
            .unwrap();
        assert_eq!(message.chat_id, chat);
        assert_eq!(message.text, text);
        assert_eq!(
            message
                .attachments
                .iter()
                .map(|item| item.file_id.as_str())
                .collect::<Vec<_>>(),
            files
        );
    }
    assert_eq!(
        sent.iter()
            .find(|call| call.body["chat_id"] == -2)
            .unwrap()
            .body["reply_parameters"]["message_id"],
        102
    );
}

#[tokio::test]
async fn flushes_pending_albums_on_shutdown_and_caps_an_album_at_ten() {
    let mock = Mock::start(|call, _| {
        let mut updates = (1..=11)
            .map(|id| album(id, -2, "album", None))
            .collect::<Vec<_>>();
        updates[4]["message"]["reply_to_message"] = json!({"message_id":99,"from":{"id":BOT_ID}});
        normal(call, &updates)
    })
    .await;
    let handler = Arc::new(Recorder::default());
    let running = Running::start(mock.config([1]), handler.clone());
    mock.wait_for("getUpdates", 2).await;
    running.stop().await;
    let received = handler.0.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].message_id, 101);
    assert_eq!(
        received[0]
            .reply_to
            .as_ref()
            .map(|quoted| (quoted.message_id, quoted.from_bot)),
        Some((99, true))
    );
    assert_eq!(received[0].attachments.len(), 10);
    assert_eq!(received[0].attachments[9].file_id, "file-10");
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
            json!({"text":format!("echo {}",message.text),"chat_id":-1,"parse_mode":"HTML","reply_parameters": {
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
            .all(|call| call.body["text"]
                == "Unsupported message type. Send text, photos, or files.")
    );
    let group = sent.iter().find(|call| call.body["chat_id"] == -1).unwrap();
    assert_eq!(group.body["reply_parameters"]["message_id"], 103);
}

struct Fixed(String);

#[async_trait]
impl Handler for Fixed {
    async fn handle(&self, _: Incoming, _: Chat) -> Option<String> {
        Some(self.0.clone())
    }
}

#[tokio::test]
async fn splits_long_replies_at_last_newline_and_utf16_boundaries() {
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
    assert!(calls.iter().all(|call| call.body["parse_mode"] == "HTML"
        && call.body["reply_parameters"]["message_id"] == 101));
}

#[tokio::test]
async fn outbound_client_sends_html_chunks_without_polling() {
    let mock = Mock::start(|call, index| {
        assert_eq!(call.method, "sendMessage");
        ok(json!({"message_id": 20 + index}))
    })
    .await;
    let client = Client::new(&mock.config([])).unwrap();
    let first = format!("{}\n", "x".repeat(4089));
    let second = "🙂".repeat(2048);
    let sent = client
        .send(-123, &format!("{first}{second}end"), Some(8))
        .await
        .unwrap();
    assert_eq!(sent, [20, 21, 22]);
    assert!(client.send(-123, "", None).await.unwrap().is_empty());
    let calls = mock.calls("sendMessage");
    for (call, text) in calls.iter().zip([first.as_str(), second.as_str(), "end"]) {
        assert_eq!(
            call.body,
            json!({"chat_id": -123, "text": text, "parse_mode": "HTML",
            "reply_parameters":{"message_id":8,"allow_sending_without_reply":true}})
        );
    }
}

#[tokio::test]
async fn renders_markdown_replies_as_telegram_html() {
    let mock = Mock::start(|call, _| normal(call, &[update(1, 1, 1, Some("/md"))])).await;
    let reply = "# Plan\n\n**Bold** and `a<b`\n\n```rust\nfn main() {}\n```";
    let running = Running::start(mock.config([1]), Arc::new(Fixed(reply.into())));
    let sent = mock.wait_for("sendMessage", 1).await;
    running.stop().await;
    assert_eq!(
        sent[0].body,
        json!({
            "chat_id": 1,
            "text": "<b>Plan</b>\n\n<b>Bold</b> and <code>a&lt;b</code>\n\n\
                     <pre><code class=\"language-rust\">fn main() {}</code></pre>",
            "parse_mode": "HTML",
        })
    );
}

#[tokio::test]
async fn resends_a_part_as_plain_text_when_telegram_cannot_parse_it() {
    let mock = Mock::start(|call, index| {
        if call.method == "sendMessage" && index == 0 {
            reply(
                "400 Bad Request",
                json!({"ok":false,"error_code":400,
                    "description":"Bad Request: can't parse entities: unexpected end tag"}),
            )
        } else {
            ok(json!({"message_id": 20}))
        }
    })
    .await;
    let client = Client::new(&mock.config([])).unwrap();
    client.send(-1, "**a & b**", None).await.unwrap();
    client.send(-1, "*next*", None).await.unwrap();
    let calls = mock.calls("sendMessage");
    assert_eq!(
        calls.iter().map(|call| &call.body).collect::<Vec<_>>(),
        [
            &json!({"chat_id": -1, "text": "<b>a &amp; b</b>", "parse_mode": "HTML"}),
            &json!({"chat_id": -1, "text": "a & b"}),
            &json!({"chat_id": -1, "text": "<i>next</i>", "parse_mode": "HTML"}),
        ]
    );
}

#[tokio::test]
async fn keeps_the_reply_target_when_resending_plain_text() {
    let mock = Mock::start(|call, index| {
        if call.method == "sendMessage" && index == 0 {
            reply(
                "400 Bad Request",
                json!({"ok":false,"error_code":400,
                    "description":"Bad Request: can't parse entities: unsupported start tag"}),
            )
        } else {
            normal(call, &[update(1, -1, 1, Some("/md"))])
        }
    })
    .await;
    let running = Running::start(mock.config([1]), Arc::new(Fixed("_hi_".into())));
    let sent = mock.wait_for("sendMessage", 2).await;
    running.stop().await;
    let reply_to = json!({"message_id": 101, "allow_sending_without_reply": true});
    assert_eq!(
        sent.iter().map(|call| &call.body).collect::<Vec<_>>(),
        [
            &json!({"chat_id": -1, "text": "<i>hi</i>", "parse_mode": "HTML",
                "reply_parameters": reply_to}),
            &json!({"chat_id": -1, "text": "hi", "reply_parameters": reply_to}),
        ]
    );
}

#[tokio::test]
async fn reports_other_send_errors_without_resending() {
    let mock = Mock::start(|_, _| {
        reply(
            "400 Bad Request",
            json!({"ok":false,"error_code":400,"description":"Bad Request: chat not found"}),
        )
    })
    .await;
    let client = Client::new(&mock.config([])).unwrap();
    let error = client
        .send(-1, "**hi**", None)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("chat not found"), "{error}");
    assert_eq!(mock.calls("sendMessage").len(), 1);
}

fn prompt(text: &str, data: &str) -> Prompt {
    Prompt {
        html: format!("<b>{}</b>", escape_html(text)),
        buttons: vec![vec![Button {
            label: "Choose".into(),
            data: data.into(),
        }]],
    }
}

fn press(id: i64, user: i64, chat: i64, message_id: i64, data: &str) -> Value {
    json!({"update_id":id, "callback_query":{
        "id":id.to_string(), "from":{"id":user}, "data":data,
        "message":{"message_id":message_id,"chat":{"id":chat,"type":"private"}}
    }})
}

#[tokio::test]
async fn sends_html_and_supports_edit_and_close() {
    let mock = Mock::start(|call, _| normal(call, &[])).await;
    let client = Client::new(&mock.config([1])).unwrap();
    let mut asking = client
        .ask(1, &prompt("A < B & \"quoted\"", "ask"))
        .await
        .unwrap();
    let sent = mock.calls("sendMessage");
    assert_eq!(
        sent[0].body,
        json!({
            "chat_id":1, "text":"<b>A &lt; B &amp; &quot;quoted&quot;</b>", "parse_mode":"HTML",
            "reply_markup":{"inline_keyboard":[[{"text":"Choose","callback_data":"ask"}]]}
        })
    );
    assert!(
        asking
            .edit(&prompt("Invalid", &"é".repeat(33)))
            .await
            .is_err()
    );
    asking.edit(&prompt("Edited", "☑")).await.unwrap();
    asking.close("<b>Done</b>").await.unwrap();
    let edits = mock.calls("editMessageText");
    assert_eq!(
        edits.iter().map(|call| &call.body).collect::<Vec<_>>(),
        [
            &json!({"chat_id":1,"message_id":20,"text":"<b>Edited</b>","parse_mode":"HTML",
            "reply_markup":{"inline_keyboard":[[{"text":"Choose","callback_data":"☑"}]]}}),
            &json!({"chat_id":1,"message_id":20,"text":"<b>Done</b>","parse_mode":"HTML",
            "reply_markup":{"inline_keyboard":[]}}),
        ]
    );
    assert!(mock.calls("editMessageReplyMarkup").is_empty());
}

#[tokio::test]
async fn validates_callback_data_in_utf8_bytes_before_sending() {
    let mock = Mock::start(|call, _| normal(call, &[])).await;
    let client = Client::new(&mock.config([1])).unwrap();
    for data in [String::new(), "é".repeat(33)] {
        let error = client
            .ask(1, &prompt("Question", &data))
            .await
            .err()
            .unwrap();
        assert_eq!(
            error.to_string(),
            "Telegram callback data must be 1 to 64 UTF-8 bytes"
        );
    }
    assert!(mock.calls("sendMessage").is_empty());
    let asking = client
        .ask(1, &prompt("Question", &"é".repeat(32)))
        .await
        .unwrap();
    asking.close("Done").await.unwrap();
}

#[tokio::test]
async fn answers_authorized_unauthorized_and_expired_presses_without_stalling_polling() {
    let mock = Mock::start(|call, _| {
        if call.method == "answerCallbackQuery" {
            return Reply {
                delay: Duration::from_secs(2),
                ..ok(json!(true))
            };
        }
        normal(
            call,
            &[
                press(10, 9, 1, 20, "unauthorized"),
                press(11, 1, 2, 20, "expired"),
                press(12, 1, 1, 20, "accepted"),
            ],
        )
    })
    .await;
    let client = Client::new(&mock.config([1])).unwrap();
    let mut asking = client
        .ask(1, &prompt("Question", "accepted"))
        .await
        .unwrap();
    let handler = Arc::new(Recorder::default());
    let running = Running::with_client(client, handler.clone());
    assert_eq!(
        time::timeout(Duration::from_secs(1), asking.reply())
            .await
            .unwrap(),
        Some(PromptReply::Button("accepted".into()))
    );
    time::timeout(Duration::from_secs(1), mock.wait_for("getUpdates", 2))
        .await
        .unwrap();
    let mut answers = mock.wait_for("answerCallbackQuery", 3).await;
    answers.sort_by_key(|call| call.body["callback_query_id"].as_str().unwrap().to_owned());
    assert_eq!(
        answers.iter().map(|call| &call.body).collect::<Vec<_>>(),
        [
            &json!({"callback_query_id":"10","text":"Not authorized."}),
            &json!({"callback_query_id":"11","text":"This prompt is no longer active."}),
            &json!({"callback_query_id":"12"}),
        ]
    );
    let removals = mock.wait_for("editMessageReplyMarkup", 1).await;
    assert_eq!(
        removals[0].body,
        json!({"chat_id":2,"message_id":20,"reply_markup":{"inline_keyboard":[]}})
    );
    asking.close("Done").await.unwrap();
    running.stop().await;
    assert_eq!(mock.calls("editMessageReplyMarkup").len(), 1);
    assert!(handler.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn removes_buttons_when_the_asking_handle_is_dropped() {
    let mock = Mock::start(|call, _| normal(call, &[])).await;
    let client = Client::new(&mock.config([1])).unwrap();
    let asking = client.ask(-100, &prompt("Question", "ask")).await.unwrap();
    drop(asking);
    let removals = mock.wait_for("editMessageReplyMarkup", 1).await;
    assert_eq!(
        removals[0].body,
        json!({"chat_id":-100,"message_id":20,"reply_markup":{"inline_keyboard":[]}})
    );
}

#[tokio::test]
async fn removes_buttons_when_a_prompt_send_is_cancelled_in_flight() {
    let mock = Mock::start(|call, _| {
        if call.method == "sendMessage" {
            Reply {
                delay: Duration::from_millis(300),
                ..ok(json!({"message_id":20}))
            }
        } else {
            normal(call, &[])
        }
    })
    .await;
    let client = Client::new(&mock.config([1])).unwrap();
    let prompt = prompt("Question", "ask");
    let mut send = Box::pin(client.ask(-100, &prompt));
    tokio::select! {
        _ = mock.wait_for("sendMessage", 1) => (),
        _ = &mut send => panic!("send finished before it could be cancelled"),
    }
    drop(send);
    let removals = mock.wait_for("editMessageReplyMarkup", 1).await;
    assert_eq!(
        removals[0].body,
        json!({"chat_id":-100,"message_id":20,"reply_markup":{"inline_keyboard":[]}})
    );
}

struct Gated {
    started: mpsc::UnboundedSender<String>,
    release: Notify,
}

#[async_trait]
impl Handler for Gated {
    async fn handle(&self, message: Incoming, _: Chat) -> Option<String> {
        self.started.send(message.text.clone()).unwrap();
        if message.text == "first" {
            self.release.notified().await;
        }
        Some(message.text)
    }
}

#[tokio::test]
async fn one_chat_runs_serially_without_automatic_typing() {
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
    assert!(mock.calls("sendChatAction").is_empty());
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

struct Reacts;

#[async_trait]
impl Handler for Reacts {
    async fn handle(&self, message: Incoming, chat: Chat) -> Option<String> {
        let quote = message.reply_to.unwrap();
        assert_eq!(quote.message_id, 77);
        assert!(quote.from_bot);
        assert_eq!(quote.text.as_deref(), Some("quoted caption"));
        chat.react(message.message_id, Some("👀")).await.unwrap();
        chat.typing().await.unwrap();
        assert_eq!(
            chat.send("progress", Some(message.message_id))
                .await
                .unwrap(),
            [20]
        );
        chat.react(message.message_id, None).await.unwrap();
        None
    }
}

#[tokio::test]
async fn incoming_quotes_expose_text_and_handlers_can_react_and_send() {
    let mut incoming = replying(10, -1, Some("first"));
    incoming["message"]["reply_to_message"]["message_id"] = json!(77);
    incoming["message"]["reply_to_message"]["caption"] = json!("quoted caption");
    let mock = Mock::start(move |call, _| normal(call, std::slice::from_ref(&incoming))).await;
    let running = Running::start(mock.config([1]), Arc::new(Reacts));
    let reactions = mock.wait_for("setMessageReaction", 2).await;
    running.stop().await;
    assert_eq!(
        reactions[0].body,
        json!({"chat_id":-1,"message_id":110,
        "reaction":[{"type":"emoji","emoji":"👀"}]})
    );
    assert_eq!(reactions[1].body["reaction"], json!([]));
    assert_eq!(mock.calls("sendChatAction").len(), 1);
    assert_eq!(
        mock.calls("sendMessage")[0].body["reply_parameters"]["message_id"],
        110
    );
}

#[tokio::test]
async fn a_prompt_can_quote_its_trigger() {
    let mock = Mock::start(|call, _| normal(call, &[])).await;
    let client = Client::new(&mock.config([])).unwrap();
    let asking = client
        .ask_with_reply(-1, &prompt("Question", "answer"), Some(17))
        .await
        .unwrap();
    assert_eq!(
        mock.calls("sendMessage")[0].body["reply_parameters"],
        json!({"message_id":17,"allow_sending_without_reply":true})
    );
    asking.close("closed").await.unwrap();
}

#[tokio::test]
async fn intercepts_text_replies_while_the_same_chat_handler_is_busy() {
    const ANSWER: &str = "  Use the @Cortana_Bot docs\nplease.";
    let ready = Arc::new(AtomicBool::new(false));
    let mock = Mock::start({
        let ready = ready.clone();
        move |call, _| {
            if call.method == "getUpdates"
                && call.body["offset"] == 11
                && ready.load(Ordering::SeqCst)
            {
                let mut answer = replying(11, 1, Some(ANSWER));
                answer["message"]["reply_to_message"]["message_id"] = json!(20);
                return ok(json!([answer, update(12, 1, 1, Some("second"))]));
            }
            normal(call, &[update(10, 1, 1, Some("first"))])
        }
    })
    .await;
    let (started, mut events) = mpsc::unbounded_channel();
    let gated = Arc::new(Gated {
        started,
        release: Notify::new(),
    });
    let client = Client::new(&mock.config([1])).unwrap();
    let running = Running::with_client(client.clone(), gated.clone());
    assert_eq!(
        time::timeout(Duration::from_secs(3), events.recv())
            .await
            .unwrap()
            .as_deref(),
        Some("first")
    );
    let mut asking = client.ask(1, &prompt("Question", "ask")).await.unwrap();
    ready.store(true, Ordering::SeqCst);
    assert_eq!(
        time::timeout(Duration::from_secs(3), asking.reply())
            .await
            .unwrap(),
        Some(PromptReply::Text(ANSWER.into()))
    );
    assert!(events.try_recv().is_err());
    assert_eq!(mock.calls("sendMessage").len(), 1);
    asking.close("Done").await.unwrap();
    gated.release.notify_one();
    mock.wait_for("sendMessage", 3).await;
    running.stop().await;
    assert_eq!(events.try_recv().unwrap(), "second");
    assert!(events.try_recv().is_err());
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
async fn redacts_bot_api_descriptions_and_bounds_identification_retries() {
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
        Client::new(&mock.config([])).unwrap(),
        Arc::new(Recorder::default()),
        ConflictPolicy::Standalone,
        |_| async {},
        std::future::pending(),
    )
    .await
    .unwrap_err();
    assert_eq!(error, PollError::Unreachable);
    assert!(!error.to_string().contains(TOKEN));
    assert_eq!(mock.calls("getMe").len(), 3);
}

#[tokio::test]
async fn managed_polling_returns_a_sustained_conflict_with_redacted_progress() {
    let mock = Mock::start(|call, _| {
        if call.method == "getUpdates" {
            reply("409 Conflict", json!({
                "ok":false, "description":format!("terminated by other getUpdates request {TOKEN} 100000001"),
            }))
        } else {
            normal(call, &[])
        }
    }).await;
    let mut progress = Vec::new();
    let error = time::timeout(
        Duration::from_secs(7),
        run(
            Client::new(&mock.config([])).unwrap(),
            Arc::new(Recorder::default()),
            ConflictPolicy::Managed,
            |status| {
                progress.push(status);
                std::future::ready(())
            },
            std::future::pending(),
        ),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(error, PollError::Conflict);
    assert_eq!(mock.calls("getUpdates").len(), 3);
    assert_eq!(
        progress[0],
        PollStatus::Connected {
            username: "Cortana_Bot".into()
        }
    );
    assert_eq!(progress.len(), 3);
    for status in &progress[1..] {
        let PollStatus::Retrying { error, retry_at } = status else {
            panic!("expected retrying")
        };
        assert!(*retry_at > 0 && error.contains("409"));
        assert!(!error.contains(TOKEN) && !error.contains("100000001"));
    }
}

#[tokio::test]
async fn standalone_polling_keeps_retrying_a_sustained_conflict() {
    let mock = Mock::start(|call, index| {
        if call.method == "getUpdates" && index < 3 {
            reply(
                "409 Conflict",
                json!({"ok":false,"description":"terminated by other getUpdates request"}),
            )
        } else {
            normal(call, &[update(1, 1, 1, Some("back online"))])
        }
    })
    .await;
    let running = Running::start(mock.config([1]), Arc::new(Recorder::default()));
    mock.wait_for("sendMessage", 1).await;
    running.stop().await;
    assert!(mock.calls("getUpdates").len() >= 4);
}

#[tokio::test]
async fn rejects_webhook_and_unauthorized_responses_without_retrying() {
    for (method, status, description, expected) in [
        (
            "getUpdates",
            "409 Conflict",
            "can't use getUpdates method while webhook is active",
            PollError::Webhook,
        ),
        (
            "getUpdates",
            "401 Unauthorized",
            "bad token",
            PollError::Unauthorized,
        ),
        (
            "getMe",
            "404 Not Found",
            "unknown token",
            PollError::Unauthorized,
        ),
    ] {
        let mock = Mock::start(move |call, _| {
            if call.method == method {
                reply(
                    status,
                    json!({"ok":false, "description":format!("{description} {TOKEN}")}),
                )
            } else {
                normal(call, &[])
            }
        })
        .await;
        for policy in [ConflictPolicy::Managed, ConflictPolicy::Standalone] {
            let error = time::timeout(
                Duration::from_secs(2),
                run(
                    Client::new(&mock.config([])).unwrap(),
                    Arc::new(Recorder::default()),
                    policy,
                    |_| async {},
                    std::future::pending(),
                ),
            )
            .await
            .unwrap()
            .unwrap_err();
            assert_eq!(error, expected);
            assert!(!error.to_string().contains(TOKEN));
        }
        assert_eq!(mock.calls(method).len(), 2);
        assert!(mock.calls("deleteWebhook").is_empty());
    }
}

#[tokio::test]
async fn changing_the_allowlist_is_visible_to_the_running_poller() {
    let updated = Arc::new(AtomicBool::new(false));
    let second = updated.clone();
    let mock = Mock::start(move |call, _| {
        let offset = call.body["offset"].as_i64().unwrap_or_default();
        let updates = if offset == 0 {
            vec![update(1, 100000001, 100000001, Some("first allowed"))]
        } else if second.load(Ordering::SeqCst) && offset < 4 {
            vec![
                update(2, 100000001, 100000001, Some("now denied")),
                update(3, 100000003, 100000003, Some("now allowed")),
            ]
        } else {
            Vec::new()
        };
        if call.method == "getUpdates" {
            Reply {
                delay: Duration::from_millis(20),
                ..ok(json!(updates))
            }
        } else {
            normal(call, &[])
        }
    })
    .await;
    let client = Client::new(&mock.config([100000001])).unwrap();
    let recorder = Arc::new(Recorder::default());
    let running = Running::with_client(client.clone(), recorder.clone());
    mock.wait_for("sendMessage", 1).await;
    client.set_allowed_users(HashSet::from([100000003]));
    updated.store(true, Ordering::SeqCst);
    mock.wait_for("sendMessage", 3).await;
    running.stop().await;
    assert_eq!(mock.calls("getMe").len(), 1);
    let recorded = recorder.0.lock().unwrap();
    assert_eq!(
        recorded
            .iter()
            .map(|message| message.text.as_str())
            .collect::<Vec<_>>(),
        ["first allowed", "now allowed"]
    );
}

#[tokio::test]
async fn closes_outstanding_approvals_and_rejects_stale_client_handles() {
    let mock = Mock::start(|call, _| normal(call, &[])).await;
    let client = Client::new(&mock.config([100000001])).unwrap();
    let prompt = prompt("Approve", "yes");
    let mut asking = client.ask(100000001, &prompt).await.unwrap();
    client.stop_sending();
    assert!(client.ask(100000001, &prompt).await.is_err());
    assert!(client.send(100000001, "late", None).await.is_err());
    client.close_prompts().await;
    assert_eq!(asking.reply().await, None);
    drop(asking);
    assert_eq!(mock.calls("sendMessage").len(), 1);
    assert_eq!(mock.calls("editMessageReplyMarkup").len(), 1);
}
