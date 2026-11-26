use std::{collections::HashSet, fs, sync::Arc, time::Duration};

use cortana_core::{Agent, EntryKind, Message, RunOptions, Tape, TapeStore};
use cortana_mcp::{HttpAuth, Mcp, McpConfig, ServerConfig, Transport};
use cortana_provider_openai::{OpenAiConfig, OpenAiModel};
use cortana_store_sqlite::SqliteTapeStore;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::timeout,
};

use crate::{Owners, loop_guard::LoopGuard, test_support::Temp};

// Four one-pixel PNGs with different colors and the same size.
const SCREENSHOTS: [&str; 4] = [
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGM4IScHAAK2AQU0pnWqAAAAAElFTkSuQmCC",
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGOQOyEHAAIMAQUtuDZBAAAAAElFTkSuQmCC",
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGOQkzsBAAFiAQURG6MhAAAAAElFTkSuQmCC",
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGOQk5MDAAC4AFuF/QUSAAAAAElFTkSuQmCC",
];

fn mcp_reply(body: &Value, captures: &mut usize) -> Option<Value> {
    let id = body.get("id")?;
    let result = match body["method"].as_str().unwrap() {
        "initialize" => json!({
            "protocolVersion": body["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake-camera", "version": "1"},
        }),
        "tools/list" => json!({"tools": [{
            "name": "screenshot",
            "inputSchema": {"type": "object"},
            "annotations": {"readOnlyHint": true, "openWorldHint": false},
        }]}),
        "tools/call" => {
            assert_eq!(body["params"]["name"], "screenshot");
            let data = SCREENSHOTS[*captures];
            *captures += 1;
            json!({"content": [{"type":"image","mimeType":"image/png","data":data}]})
        }
        // An error on server/discover makes the client use the initialize lifecycle.
        _ => {
            return Some(json!({
                "jsonrpc": "2.0", "id": id, "error": {"code":-32601,"message":"Method not found"},
            }));
        }
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

async fn serve(listener: TcpListener) -> Vec<Value> {
    let mut requests = Vec::new();
    let mut captures = 0;
    loop {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut input = BufReader::new(&mut stream);
        let mut line = String::new();
        if input.read_line(&mut line).await.unwrap() == 0 {
            continue;
        }
        let mut words = line.split_whitespace();
        let (method, path) = (words.next().unwrap(), words.next().unwrap());
        let mut length = 0;
        loop {
            let mut header = String::new();
            input.read_line(&mut header).await.unwrap();
            if header.trim().is_empty() {
                break;
            }
            let (name, value) = header.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        input.read_exact(&mut body).await.unwrap();
        let (status, mime, reply) = match (method, path) {
            ("POST", "/mcp") => {
                match mcp_reply(&serde_json::from_slice(&body).unwrap(), &mut captures) {
                    Some(reply) => ("200 OK", "application/json", reply.to_string()),
                    None => ("202 Accepted", "application/json", String::new()),
                }
            }
            ("POST", "/v1/chat/completions") => {
                requests.push(serde_json::from_slice(&body).unwrap());
                let step = requests.len();
                let delta = if step <= SCREENSHOTS.len() {
                    json!({"tool_calls": [{
                        "index": 0, "type": "function",
                        "function": {"name": "mcp_call", "arguments": "{\"name\":\"camera__screenshot\"}"},
                    }]})
                } else {
                    json!({"content": "Captured four screenshots."})
                };
                let chunk = json!({"choices": [{"index": 0, "delta": delta}]});
                (
                    "200 OK",
                    "text/event-stream",
                    format!("data: {chunk}\n\ndata: [DONE]\n\n"),
                )
            }
            _ => ("405 Method Not Allowed", "text/plain", String::new()),
        };
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len(),
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        if requests.len() > SCREENSHOTS.len() {
            assert_eq!(captures, SCREENSHOTS.len());
            return requests;
        }
    }
}

#[tokio::test]
async fn mcp_images_reach_openai_and_leave_a_text_only_sqlite_tape() {
    let dir = Temp::new();
    let database = dir.0.join("transcripts.db");
    let store = Arc::new(SqliteTapeStore::open(&database).unwrap());
    let tape = Tape::new("test", store.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(serve(listener));
    let mcp = Mcp::open(
        McpConfig {
            servers: vec![ServerConfig::new(
                "camera".parse().unwrap(),
                Transport::Http {
                    url: format!("{base}/mcp"),
                    headers: Default::default(),
                    auth: HttpAuth::None,
                },
            )],
            catalog_path: dir.0.join("mcp-catalog.json"),
            approvals_path: dir.0.join("mcp-approvals.json"),
            images_dir: dir.0.join("mcp-images"),
            ..Default::default()
        },
        Arc::new(Owners::new(None, None)),
    )
    .unwrap();
    let model = OpenAiModel::new(OpenAiConfig {
        base_url: format!("{base}/v1"),
        model: "test-vision".into(),
        read_timeout: Duration::from_secs(5),
        ..Default::default()
    })
    .unwrap();
    let mut builder = Agent::builder(Arc::new(model))
        .store(store.clone())
        .hook(mcp.hook())
        .hook(LoopGuard::wrap_up().hook())
        .tool_source(mcp.tool_source());
    for tool in mcp.tools() {
        builder = builder.tool(tool);
    }
    let agent = builder.build();
    let output = timeout(
        Duration::from_secs(10),
        agent.run(&tape, "Capture four screenshots.", RunOptions::default()),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(output.text, "Captured four screenshots.");
    assert_eq!(output.steps, 5);
    let requests = server.await.unwrap();
    // LoopGuard would nudge at step five if four identical calls had identical results.
    assert_eq!(requests[4]["messages"][0], requests[3]["messages"][0]);
    // The mock omits tool call IDs, so the provider uses "call_0" on all four turns.
    for (step, request) in requests.iter().enumerate() {
        let messages = request["messages"].as_array().unwrap();
        let attached = messages
            .windows(2)
            .filter_map(|pair| {
                let image = pair[1]["content"]
                    .as_array()?
                    .iter()
                    .find(|part| part["type"] == "image_url")?;
                assert_eq!(pair[0]["role"], "tool");
                assert_eq!(pair[1]["role"], "user");
                assert!(
                    pair[0]["content"]
                        .as_str()
                        .unwrap()
                        .starts_with("[image image/png, 1 KB, sha256 ")
                );
                Some((
                    pair[0]["tool_call_id"].as_str().unwrap(),
                    image["image_url"]["url"].as_str().unwrap(),
                ))
            })
            .collect::<Vec<_>>();
        let oldest = step.saturating_sub(3);
        let expected = (oldest..step)
            .map(|index| {
                (
                    "call_0",
                    format!("data:image/png;base64,{}", SCREENSHOTS[index]),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            attached,
            expected
                .iter()
                .map(|(id, url)| (*id, url.as_str()))
                .collect::<Vec<_>>()
        );
    }

    mcp.shutdown().await;
    drop(agent);
    drop(tape);
    drop(store);
    let entries = SqliteTapeStore::open(&database)
        .unwrap()
        .read("test")
        .await
        .unwrap();
    let mut captions = HashSet::new();
    let mut audit_count = 0;
    for entry in &entries {
        match &entry.kind {
            EntryKind::Message(Message::Tool(result)) => {
                assert!(result.images.is_empty());
                assert!(
                    serde_json::to_value(result)
                        .unwrap()
                        .get("images")
                        .is_none()
                );
                assert!(
                    result
                        .content
                        .starts_with("[image image/png, 1 KB, sha256 ")
                );
                assert!(
                    captions.insert(&result.content),
                    "duplicate caption: {}",
                    result.content
                );
            }
            EntryKind::Event { name, data } if name == "mcp_image" => {
                audit_count += 1;
                assert_eq!(data["images"].as_array().unwrap().len(), 1);
            }
            _ => {}
        }
    }
    assert_eq!(captions.len(), SCREENSHOTS.len());
    assert_eq!(audit_count, SCREENSHOTS.len());
    let serialized = serde_json::to_string(&entries).unwrap();
    let db_bytes = fs::read(database).unwrap();
    for screenshot in SCREENSHOTS {
        assert!(!serialized.contains(screenshot));
        assert!(
            !db_bytes
                .windows(screenshot.len())
                .any(|bytes| bytes == screenshot.as_bytes())
        );
    }
}
