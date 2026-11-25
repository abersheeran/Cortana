use std::sync::{Arc, Mutex};

use rmcp::service::{ClientCacheConfig, ClientServiceExt};
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream},
    time,
};

use super::*;
use crate::{
    stdio::lifecycle,
    testing::{server, settle},
};

/// What a fake server answers one message with: any number of messages to send back.
type Script = fn(&Value) -> Vec<Value>;

/// A newline-delimited JSON-RPC server on `stream` that sends what `script` says for each
/// message, and records every message it got.
fn serve(stream: DuplexStream, script: Script) -> Arc<Mutex<Vec<Value>>> {
    let received = Arc::new(Mutex::new(Vec::new()));
    let log = received.clone();
    tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(stream);
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let replies = script(&message);
            log.lock().unwrap().push(message);
            for reply in replies {
                let line = format!("{reply}\n");
                if write.write_all(line.as_bytes()).await.is_err() {
                    return;
                }
            }
        }
    });
    received
}

fn result(message: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": message["id"], "result": result})
}

fn not_found(message: &Value) -> Value {
    let error = json!({"code": -32601, "message": "Method not found"});
    json!({"jsonrpc": "2.0", "id": message["id"], "error": error})
}

/// A 2026-07-28 server whose tools list changes: it acknowledges a listen request and at
/// once says the tools changed on that stream. Its `tools/list` lasts a minute.
fn current(message: &Value) -> Vec<Value> {
    let meta = |id: &Value| json!({"io.modelcontextprotocol/subscriptionId": id});
    match message["method"].as_str() {
        Some("server/discover") => vec![result(
            message,
            json!({
                "resultType": "complete",
                "supportedVersions": ["2026-07-28"],
                "capabilities": {"tools": {"listChanged": true}},
                "ttlMs": 0,
                "cacheScope": "private",
                "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "fake", "version": "1.0.0"}},
            }),
        )],
        Some("subscriptions/listen") => {
            let id = &message["id"];
            vec![
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/subscriptions/acknowledged",
                    "params": {"_meta": meta(id), "notifications": {"toolsListChanged": true}},
                }),
                json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/tools/list_changed",
                    "params": {"_meta": meta(id)},
                }),
            ]
        }
        Some("tools/list") => vec![result(
            message,
            json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"}}], "ttlMs": 60_000}),
        )],
        Some(_) if message.get("id").is_some() => vec![not_found(message)],
        _ => Vec::new(),
    }
}

/// A pre-2026 server that, once initialized, says on the session that its prompts and then
/// its tools changed. Its `tools/list` gives no `ttlMs`.
fn legacy(message: &Value) -> Vec<Value> {
    match message["method"].as_str() {
        Some("initialize") => vec![result(
            message,
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {"tools": {"listChanged": true}, "prompts": {"listChanged": true}},
                "serverInfo": {"name": "fake", "version": "1.0.0"},
            }),
        )],
        Some("notifications/initialized") => [
            "notifications/prompts/list_changed",
            "notifications/tools/list_changed",
        ]
        .map(|method| json!({"jsonrpc": "2.0", "method": method}))
        .to_vec(),
        Some("tools/list") => vec![result(
            message,
            json!({"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}),
        )],
        Some(_) if message.get("id").is_some() => vec![not_found(message)],
        _ => Vec::new(),
    }
}

/// Connects a client watching with `watcher` to a fake server running `script`, and
/// subscribes as [`Transports`] does.
async fn connect(
    watcher: &Watcher,
    script: Script,
) -> (
    rmcp::service::RunningService<RoleClient, Watcher>,
    Arc<Mutex<Vec<Value>>>,
) {
    let (client, server_side) = tokio::io::duplex(64 * 1024);
    let received = serve(server_side, script);
    let service = watcher
        .clone()
        .serve_with_lifecycle(client, lifecycle())
        .await
        .expect("the fake server connects");
    service
        .set_response_cache_config(ClientCacheConfig::disabled())
        .await;
    subscribe(service.peer(), &"fake".parse().unwrap(), watcher);
    (service, received)
}

/// Waits, without sleeping, until `done` holds; fails after 5 s.
async fn until(done: impl Fn() -> bool) {
    let wait = async {
        while !done() {
            tokio::task::yield_now().await;
        }
    };
    time::timeout(Duration::from_secs(5), wait)
        .await
        .expect("the condition holds in time");
}

fn methods(received: &Mutex<Vec<Value>>) -> Vec<String> {
    received
        .lock()
        .unwrap()
        .iter()
        .filter_map(|message| message["method"].as_str().map(str::to_owned))
        .collect()
}

#[test]
fn the_filter_follows_the_config() {
    let mut config = server("fake");
    config.prompts = false;
    config.resources = false;
    let only_tools = Watcher::new(&config, Changes::default()).filter();
    assert_eq!(
        only_tools,
        SubscriptionFilter::builder().tools_list_changed().build()
    );
    config.prompts = true;
    config.resources = true;
    let all = Watcher::new(&config, Changes::default()).filter();
    let expected = SubscriptionFilter::builder()
        .tools_list_changed()
        .prompts_list_changed()
        .resources_list_changed()
        .build();
    assert_eq!(all, expected);
}

#[tokio::test]
async fn a_current_server_reports_changes_on_a_subscription() {
    let changes = Changes::default();
    let mut config = server("fake");
    config.prompts = true;
    let watcher = Watcher::new(&config, changes.clone());
    let (service, received) = connect(&watcher, current).await;

    until(|| changes.count() == 1).await;
    let listen = received
        .lock()
        .unwrap()
        .iter()
        .find(|message| message["method"] == "subscriptions/listen")
        .cloned()
        .expect("Cortana subscribed");
    // The server does not advertise prompt changes, so only tools are asked for.
    assert_eq!(
        listen["params"]["notifications"],
        json!({"toolsListChanged": true})
    );

    let tools = list_tools(service.peer()).await.unwrap();
    assert_eq!(tools.items.len(), 1);
    // rmcp gives what is left of the ttl.
    let ttl = tools.ttl.expect("the list gave a ttl");
    assert!(
        ttl > Duration::from_secs(59) && ttl <= Duration::from_secs(60),
        "{ttl:?}"
    );
    let _ = service.cancel().await;
}

#[tokio::test]
async fn a_legacy_server_reports_changes_on_the_session() {
    let changes = Changes::default();
    let mut config = server("fake");
    config.prompts = false;
    let watcher = Watcher::new(&config, changes.clone());
    let (service, received) = connect(&watcher, legacy).await;

    // The prompt change came first, but prompts are off, so only the tool change counts.
    until(|| changes.count() == 1).await;
    settle().await;
    assert_eq!(changes.count(), 1);
    assert!(!methods(&received).contains(&"subscriptions/listen".to_owned()));

    let tools = list_tools(service.peer()).await.unwrap();
    assert_eq!(tools.ttl, None);
    let _ = service.cancel().await;
}

#[test]
fn notices_count_only_watched_lists() {
    use rmcp::model::{
        PromptListChangedNotification, ResourceListChangedNotification, ToolListChangedNotification,
    };
    let changes = Changes::default();
    let mut config = server("fake");
    config.prompts = false;
    config.resources = true;
    let watcher = Watcher::new(&config, changes.clone());
    watcher.notice(&ServerNotification::PromptListChangedNotification(
        PromptListChangedNotification::default(),
    ));
    assert_eq!(changes.count(), 0);
    watcher.notice(&ServerNotification::ResourceListChangedNotification(
        ResourceListChangedNotification::default(),
    ));
    watcher.notice(&ServerNotification::ToolListChangedNotification(
        ToolListChangedNotification::default(),
    ));
    assert_eq!(changes.count(), 2);
}
