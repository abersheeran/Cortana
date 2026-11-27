use std::sync::{Arc, Mutex};

use cortana_channel_telegram::{Client, OutboundMedia, SendMediaKind, SentMedia, TelegramConfig};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::{JoinHandle, JoinSet},
};

const TOKEN: &str = "123:private-fixture-token";
const MIB: usize = 1024 * 1024;

struct Request {
    line: String,
    content_type: String,
    body: Vec<u8>,
}

impl Request {
    fn form(&self) -> (&str, &str) {
        let boundary = self
            .content_type
            .strip_prefix("multipart/form-data; boundary=")
            .unwrap();
        let body = std::str::from_utf8(&self.body).unwrap();
        assert!(body.starts_with(&format!("--{boundary}\r\n")));
        assert!(body.ends_with(&format!("\r\n--{boundary}--\r\n")));
        (boundary, body)
    }
}

struct Mock {
    client: Client,
    requests: Arc<Mutex<Vec<Request>>>,
    server: JoinHandle<()>,
}

impl Mock {
    async fn start(respond: impl Fn(usize, &Request) -> Vec<u8> + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = TelegramConfig::new(TOKEN, Default::default());
        config.api_base = format!("http://{}/gateway/", listener.local_addr().unwrap());
        let client = Client::new(&config).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let respond = Arc::new(respond);
        let server = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                let (mut stream, _) = tokio::select! {
                    result = listener.accept() => result.unwrap(),
                    Some(joined) = connections.join_next() => { joined.unwrap(); continue; }
                };
                let respond = respond.clone();
                let log = log.clone();
                connections.spawn(async move {
                    let mut reader = BufReader::new(&mut stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap() == 0 {
                        return;
                    }
                    let mut len = 0;
                    let mut content_type = String::new();
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).await.unwrap();
                        if header.trim().is_empty() {
                            break;
                        }
                        let (key, value) = header.split_once(':').unwrap();
                        match key.to_ascii_lowercase().as_str() {
                            "content-length" => len = value.trim().parse().unwrap(),
                            "content-type" => content_type = value.trim().into(),
                            _ => (),
                        }
                    }
                    let mut body = vec![0; len];
                    reader.read_exact(&mut body).await.unwrap();
                    let request = Request {
                        line,
                        content_type,
                        body,
                    };
                    let bytes = {
                        let mut log = log.lock().unwrap();
                        let bytes = respond(log.len(), &request);
                        log.push(request);
                        bytes
                    };
                    let _ = stream.write_all(&bytes).await;
                });
            }
        });
        Self {
            client,
            requests,
            server,
        }
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn response(status: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    let mut response =
        format!("HTTP/1.1 {status}\r\nConnection: close\r\n{headers}\r\n").into_bytes();
    response.extend_from_slice(body);
    response
}

fn bytes(body: &[u8]) -> Vec<u8> {
    response(
        "200 OK",
        &format!("Content-Length: {}\r\n", body.len()),
        body,
    )
}

fn ok(result: Value) -> Vec<u8> {
    bytes(json!({"ok":true,"result":result}).to_string().as_bytes())
}

fn bad(detail: &str) -> Vec<u8> {
    let body = json!({"ok":false,"error_code":400,"description":detail}).to_string();
    response(
        "400 Bad Request",
        &format!("Content-Length: {}\r\n", body.len()),
        body.as_bytes(),
    )
}

#[tokio::test]
async fn downloads_only_bounded_bytes_from_the_file_endpoint() {
    let mock = Mock::start(|index, request| match index {
        0 => {
            assert_eq!(
                request.line,
                format!("POST /gateway/bot{TOKEN}/getFile HTTP/1.1\r\n")
            );
            assert_eq!(
                serde_json::from_slice::<Value>(&request.body).unwrap(),
                json!({"file_id":"file"})
            );
            ok(json!({"file_size":5,"file_path":"photos/name..with space.jpg"}))
        }
        1 => {
            assert_eq!(
                request.line,
                format!("GET /gateway/file/bot{TOKEN}/photos/name..with%20space.jpg HTTP/1.1\r\n")
            );
            bytes(b"image")
        }
        2 => ok(json!({"file_size":6,"file_path":"file"})),
        3 => ok(json!({"file_path":"file"})),
        4 => bytes(b"too large per content length"),
        5 => ok(json!({"file_size":1,"file_path":"file"})),
        6 => response(
            "200 OK",
            "Transfer-Encoding: chunked\r\n",
            b"3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n",
        ),
        _ => panic!("unexpected request"),
    })
    .await;
    assert_eq!(
        mock.client.download("file", 5).await.unwrap().bytes,
        b"image"
    );
    for _ in 0..3 {
        let error = mock.client.download("large", 5).await.unwrap_err();
        assert!(error.to_string().contains("download limit"));
    }
    assert_eq!(mock.requests.lock().unwrap().len(), 7);
}

#[tokio::test]
async fn rejects_invalid_paths_redirects_and_redacts_tokens_from_errors() {
    let invalid = [
        "",
        "/absolute",
        "a/../b",
        "a/./b",
        "a//b",
        "a/",
        "a\\b",
        "a?foo",
        "a#bar",
        "a\u{85}b",
        "a\0",
    ];
    let mock = Mock::start(move |index, _| {
        if let Some(path) = invalid.get(index) {
            return ok(json!({"file_path":path}));
        }
        match index - invalid.len() {
            0 => ok(json!({})),
            1 => bad(&format!("Echoed bot token: {TOKEN}")),
            2 => ok(json!({"file_path":"file"})),
            3 => response(
                "302 Found",
                &format!("Location: /bot{TOKEN}/echo\r\nContent-Length: 0\r\n"),
                b"",
            ),
            4 => ok(json!({"file_path":"file"})),
            5 => response("200 OK", "Content-Length: 100\r\n", b"incomplete"),
            _ => panic!("unexpected request"),
        }
    })
    .await;
    for _ in 0..=invalid.len() {
        let err = mock.client.download("file", 1024).await.unwrap_err();
        assert!(err.to_string().contains("invalid file path"));
    }
    for status in [Some(400), Some(302), None] {
        let err = mock.client.download("file", 1024).await.unwrap_err();
        assert_eq!(err.status_code(), status);
        assert!(!format!("{err} {err:?}").contains(TOKEN));
        assert!(!format!("{err} {err:?}").contains("private-fixture-token"));
    }
    assert_eq!(mock.requests.lock().unwrap().len(), invalid.len() + 6);
}

fn outbound(kind: SendMediaKind) -> OutboundMedia {
    OutboundMedia {
        kind,
        file_name: "媒体.bin".into(),
        mime_type: "application/octet-stream".into(),
        bytes: b"fixture bytes".to_vec(),
        caption: None,
        fallback_to_document: false,
    }
}

#[tokio::test]
async fn uploads_every_kind_with_multipart_fields_and_a_safe_filename() {
    let mock = Mock::start(|index, _| ok(json!({"message_id":100 + index}))).await;
    let kinds = [
        (SendMediaKind::Photo, "sendPhoto", "photo"),
        (SendMediaKind::Animation, "sendAnimation", "animation"),
        (SendMediaKind::Audio, "sendAudio", "audio"),
        (SendMediaKind::Voice, "sendVoice", "voice"),
        (SendMediaKind::Video, "sendVideo", "video"),
        (SendMediaKind::Document, "sendDocument", "document"),
    ];
    for (index, (kind, _, _)) in kinds.into_iter().enumerate() {
        let mut media = outbound(kind);
        media.file_name = "媒体 \"test\"\\part\r\n\0.bin".into();
        media.mime_type = "text/plain\r\nX-Injection: yes".into();
        let sent = mock.client.send_media(42, &media, Some(123)).await.unwrap();
        assert_eq!(
            sent,
            SentMedia {
                message_id: 100 + index as i64,
                kind
            }
        );
    }
    let requests = mock.requests.lock().unwrap();
    for (request, (_, method, field)) in requests.iter().zip(kinds) {
        assert_eq!(
            request.line,
            format!("POST /gateway/bot{TOKEN}/{method} HTTP/1.1\r\n")
        );
        let (boundary, body) = request.form();
        assert!(body.contains(&format!("name=\"chat_id\"\r\n\r\n42\r\n--{boundary}")));
        assert!(body.contains("name=\"reply_parameters\"\r\n\r\n{\"allow_sending_without_reply\":true,\"message_id\":123}\r\n"));
        assert!(body.contains(&format!(
            "name=\"{field}\"; filename=\"媒体 \\\"test\\\"\\\\part.bin\"\r\n"
        )));
        assert!(body.contains("Content-Type: application/octet-stream\r\n\r\nfixture bytes\r\n"));
        assert!(!body.contains("X-Injection"));
        assert!(!body.contains('\0'));
        assert!(!body.contains("parse_mode"));
    }
}

#[tokio::test]
async fn falls_back_to_plain_caption_and_enforces_visible_utf16_limit() {
    let mock = Mock::start(|index, _| match index {
        0 => bad("Bad Request: can't parse entities"),
        _ => ok(json!({"message_id":20})),
    })
    .await;
    let mut media = outbound(SendMediaKind::Document);
    media.caption = Some("**Here** & there 🌿".into());
    mock.client.send_media(42, &media, None).await.unwrap();
    media.caption = Some(format!("**{}**", "🌿".repeat(512)));
    mock.client.send_media(42, &media, None).await.unwrap();
    media.caption.as_mut().unwrap().push('a');
    assert!(
        mock.client
            .send_media(42, &media, None)
            .await
            .unwrap_err()
            .to_string()
            .contains("1,024")
    );
    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let (_, html) = requests[0].form();
    assert!(html.contains("name=\"caption\"\r\n\r\n<b>Here</b> &amp; there 🌿\r\n"));
    assert!(html.contains("name=\"parse_mode\"\r\n\r\nHTML\r\n"));
    let (_, plain) = requests[1].form();
    assert!(plain.contains("name=\"caption\"\r\n\r\nHere & there 🌿\r\n"));
    assert!(!plain.contains("parse_mode"));
}

#[tokio::test]
async fn retries_rejected_photos_as_documents_and_enforces_size_limits() {
    let mock = Mock::start(|index, request| {
        if request.line.contains("/sendPhoto") {
            let code = [
                "PHOTO_INVALID_DIMENSIONS",
                "IMAGE_PROCESS_FAILED",
                "PHOTO_EXT_INVALID",
                "PHOTO_SAVE_FILE_INVALID",
            ]
            .get(index / 2)
            .unwrap_or(&"PHOTO_INVALID_DIMENSIONS");
            bad(code)
        } else {
            ok(json!({"message_id":index}))
        }
    })
    .await;
    let mut media = outbound(SendMediaKind::Photo);
    media.fallback_to_document = true;
    for index in 0..4 {
        let sent = mock.client.send_media(42, &media, Some(7)).await.unwrap();
        assert_eq!(
            sent,
            SentMedia {
                message_id: index * 2 + 1,
                kind: SendMediaKind::Document
            }
        );
    }
    media.fallback_to_document = false;
    assert_eq!(
        mock.client
            .send_media(42, &media, None)
            .await
            .unwrap_err()
            .status_code(),
        Some(400)
    );
    media.bytes.resize(10 * MIB + 1, b'a');
    assert!(mock.client.send_media(42, &media, None).await.is_err());
    media.fallback_to_document = true;
    assert_eq!(
        mock.client.send_media(42, &media, None).await.unwrap().kind,
        SendMediaKind::Document
    );
    media.bytes.resize(50 * MIB + 1, 0);
    assert!(mock.client.send_media(42, &media, None).await.is_err());
    media.kind = SendMediaKind::Video;
    assert!(mock.client.send_media(42, &media, None).await.is_err());
    media.bytes.clear();
    assert!(mock.client.send_media(42, &media, None).await.is_err());
    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 10);
    for (index, request) in requests[..8].iter().enumerate() {
        assert!(request.line.contains(if index % 2 == 0 {
            "sendPhoto"
        } else {
            "sendDocument"
        }));
        assert!(request.form().1.contains("\"message_id\":7"));
    }
    assert!(requests[9].line.contains("sendDocument"));
}
