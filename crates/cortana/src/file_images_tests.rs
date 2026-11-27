use std::{fs, sync::Arc, time::Duration};

use cortana_core::{EntryKind, Message, TapeStore};
use cortana_provider_openai::{OpenAiConfig, OpenAiModel};
use cortana_store_sqlite::SqliteTapeStore;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::timeout,
};

use super::Temp;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x02\0\0\0\x90wS\xde\0\0\0\x0cIDATx\x9cc8!'\x07\0\x02\xb6\x01\x054\xa6u\xaa\0\0\0\0IEND\xaeB`\x82";
const ENCODED: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGM4IScHAAK2AQU0pnWqAAAAAElFTkSuQmCC";

async fn serve(listener: TcpListener, args: String) -> Vec<Value> {
    let mut requests = Vec::new();
    for delta in [
        json!({"tool_calls":[{"index":0,"id":"read-image","type":"function",
            "function":{"name":"file_read","arguments":args}}]}),
        json!({"content":"Viewed the image."}),
    ] {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut input = BufReader::new(&mut stream);
        let mut line = String::new();
        input.read_line(&mut line).await.unwrap();
        assert!(line.starts_with("POST /v1/chat/completions "));
        let mut length = None;
        loop {
            line.clear();
            input.read_line(&mut line).await.unwrap();
            if line.trim().is_empty() {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; length.unwrap()];
        input.read_exact(&mut body).await.unwrap();
        requests.push(serde_json::from_slice(&body).unwrap());
        let chunk = json!({"choices":[{"index":0,"delta":delta}]});
        let body = format!("data: {chunk}\n\ndata: [DONE]\n\n");
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(header.as_bytes()).await.unwrap();
        stream.write_all(body.as_bytes()).await.unwrap();
    }
    requests
}

#[tokio::test]
async fn file_read_sends_a_png_to_openai_and_keeps_the_sqlite_tape_text_only() {
    let temp = Temp::new();
    fs::create_dir(&temp.0).unwrap();
    let path = temp.0.join("sample.png");
    fs::write(&path, PNG).unwrap();
    let database = temp.0.join("transcripts.db");
    let store = Arc::new(SqliteTapeStore::open(&database).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(serve(listener, json!({"path": path}).to_string()));
    let model = Arc::new(
        OpenAiModel::new(OpenAiConfig {
            base_url,
            model: "test-vision".into(),
            read_timeout: Duration::from_secs(5),
            ..Default::default()
        })
        .unwrap(),
    );
    let app = temp.app(model.clone(), model, store.clone());
    let output = timeout(
        Duration::from_secs(10),
        app.respond("cli", "Describe the test image.", None, None),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(output, "Viewed the image.");
    let requests = server.await.unwrap();
    assert!(
        requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "file_read")
    );
    let messages = requests[1]["messages"].as_array().unwrap();
    let tool = messages
        .iter()
        .position(|message| message["role"] == "tool")
        .unwrap();
    assert_eq!(messages[tool]["tool_call_id"], "read-image");
    let caption = format!(
        "Path: {}\n[image image/png, 1 KB, sha256 a32393543759]",
        path.display()
    );
    assert_eq!(messages[tool]["content"], caption);
    let image_request = &messages[tool + 1];
    assert_eq!(image_request["role"], "user");
    let images = image_request["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|part| part["type"] == "image_url")
        .collect::<Vec<_>>();
    assert_eq!(images.len(), 1);
    assert_eq!(
        images[0]["image_url"]["url"],
        format!("data:image/png;base64,{ENCODED}")
    );

    drop(app);
    drop(store);
    let entries = SqliteTapeStore::open(&database)
        .unwrap()
        .read("cli")
        .await
        .unwrap();
    let mut tool_results = 0;
    let mut events = 0;
    for entry in &entries {
        match &entry.kind {
            EntryKind::Message(Message::Tool(result)) => {
                tool_results += 1;
                assert_eq!(result.content, caption);
                assert!(result.images.is_empty());
                assert!(!result.is_error);
            }
            EntryKind::Event { name, data } if name == "file_image" => {
                events += 1;
                assert_eq!(data["call_id"], "read-image");
                assert_eq!(data["path"], json!(path));
                assert_eq!(data["mime_type"], "image/png");
                assert_eq!(data["bytes"], PNG.len());
                assert_eq!(
                    data["sha256"],
                    "a32393543759cd58a1b5dbb5078eccd45fd69814cd60e3773e37e259f068e4ae"
                );
            }
            _ => (),
        }
    }
    assert_eq!((tool_results, events), (1, 1));
    let tape = serde_json::to_string(&entries).unwrap();
    assert!(!tape.contains(ENCODED));
    assert!(!tape.contains("\"images\""));
}
