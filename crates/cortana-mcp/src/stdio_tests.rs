use std::collections::BTreeMap;

use rmcp::model::CallToolResponse;
use serde_json::Map;
use tokio::io::AsyncBufReadExt;

use super::*;
use crate::{
    connect::{Connection, Watcher},
    render,
};

/// A pre-2026 stdio server in `sh`: it rejects `server/discover`, so the client falls back to
/// `initialize`, then answers `tools/list` and `tools/call`. Its grandchild keeps the pipes
/// open until `terminate` stops the group.
const LEGACY_SERVER: &str = r#"
sleep 30 &
echo "fake server up" >&2
reply() { printf '{"jsonrpc":"2.0","id":%s,%s}\n' "$id" "$1"; }
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"server/discover"'*)
      reply '"error":{"code":-32601,"message":"Method not found"}' ;;
    *'"method":"initialize"'*)
      reply '"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"sh-fake","version":"0.1.0"},"instructions":"Echoes."}' ;;
    *'"method":"tools/list"'*)
      reply '"result":{"tools":[{"name":"echo","description":"Echo.","inputSchema":{"type":"object"}}]}' ;;
    *'"method":"tools/call"'*)
      reply '"result":{"content":[{"type":"text","text":"pong"}],"isError":false}' ;;
  esac
done
"#;

fn sh(script: &str) -> Transport {
    Transport::Stdio {
        command: "sh".into(),
        args: vec!["-c".into(), script.into()],
        env: BTreeMap::new(),
        cwd: None,
    }
}

async fn start(transport: &Transport) -> ConnectError {
    let server = "broken".parse().unwrap();
    let started = time::timeout(
        Duration::from_secs(10),
        StdioProcess::start(&server, transport, Watcher::default()),
    );
    match started.await.expect("the start settles") {
        Ok(_) => panic!("the server should not start"),
        Err(error) => error,
    }
}

/// Starts `sh -c "<script>; echo ready; wait"` leading its own group and waits for `ready`, so
/// its background jobs exist. A task reaps the shell, as rmcp does for a real server.
async fn group(script: &str) -> u32 {
    let mut child = Command::new("sh")
        .args(["-c", &format!("{script} echo ready; wait")])
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = child.id().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).await.unwrap();
    assert_eq!(line, "ready\n");
    tokio::spawn(async move { child.wait().await });
    pgid
}

/// Whether the group empties within `within`.
async fn gone(pgid: u32, within: Duration) -> bool {
    let deadline = time::Instant::now() + within;
    while time::Instant::now() < deadline {
        if !signal(pgid, "0").await {
            return true;
        }
        time::sleep(POLL).await;
    }
    false
}

#[tokio::test]
async fn a_legacy_server_negotiates_lists_calls_and_terminates() {
    let (server, transport) = ("legacy".parse().unwrap(), sh(LEGACY_SERVER));
    let started = time::timeout(
        Duration::from_secs(20),
        StdioProcess::start(&server, &transport, Watcher::default()),
    );
    let Ok(process) = started.await.expect("the start settles") else {
        panic!("the legacy server should start");
    };
    let pgid = process.group.0.lock().unwrap().unwrap();

    let info = process.info();
    assert_eq!(info.protocol.as_deref(), Some("2025-11-25"));
    assert_eq!(info.instructions.as_deref(), Some("Echoes."));
    assert_eq!(
        info.server_info.unwrap()["name"],
        serde_json::json!("sh-fake")
    );

    let tools = process.list_tools().await.unwrap();
    assert_eq!(tools.ttl, None);
    assert_eq!(tools.items.len(), 1);
    assert_eq!(tools.items[0].name, "echo");

    let response = process.call_tool("echo", Map::new()).await.unwrap();
    let CallToolResponse::Complete(result) = response else {
        panic!("expected a complete result");
    };
    assert_eq!(render::render_call_result(&result).unwrap(), "pong");
    assert!(process.stderr_tail().contains("fake server up"));

    let closing = time::Instant::now();
    process.terminate(Duration::from_secs(5)).await;
    assert!(closing.elapsed() < Duration::from_secs(10));
    assert!(
        gone(pgid, Duration::from_secs(2)).await,
        "the grandchild is gone"
    );
    process.terminate(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_server_that_exits_reports_its_stderr() {
    let error = start(&sh("echo 'GITHUB_TOKEN is not set' >&2; exit 3")).await;
    assert!(
        error.message.starts_with("MCP handshake failed: "),
        "{}",
        error.message
    );
    assert_eq!(error.stderr, "GITHUB_TOKEN is not set\n");
}

#[tokio::test]
async fn a_missing_command_cannot_start() {
    let transport = Transport::Stdio {
        command: "/nonexistent/cortana-mcp-server".into(),
        args: Vec::new(),
        env: BTreeMap::new(),
        cwd: None,
    };
    let error = start(&transport).await;
    assert!(
        error
            .message
            .starts_with("cannot start /nonexistent/cortana-mcp-server: "),
        "{}",
        error.message
    );
    assert_eq!(error.stderr, "");
}

#[tokio::test]
async fn terminating_a_group_stops_its_grandchildren() {
    let pgid = group("sleep 30 & sleep 30 &").await;
    assert!(signal(pgid, "0").await);
    terminate_group(pgid).await;
    assert!(gone(pgid, Duration::from_secs(2)).await);
}

#[tokio::test]
async fn terminating_kills_a_group_that_ignores_sigterm() {
    let pgid = group("trap '' TERM; sleep 30 &").await;
    let started = time::Instant::now();
    terminate_group(pgid).await;
    assert!(started.elapsed() >= TERM_GRACE);
    assert!(gone(pgid, Duration::from_secs(2)).await);
}

#[tokio::test]
async fn dropping_a_group_kills_it() {
    let pgid = group("sleep 30 & sleep 30 &").await;
    drop(Group(Mutex::new(Some(pgid))));
    assert!(gone(pgid, Duration::from_secs(5)).await);
}

#[test]
fn the_stderr_tail_keeps_whole_characters() {
    let mut tail = String::new();
    push_tail(&mut tail, &"a".repeat(4_000));
    push_tail(&mut tail, "end\n");
    assert_eq!(tail.len(), 4_004);

    // 4,200 bytes of three-byte characters: the cut lands mid-character and moves forward.
    push_tail(&mut tail, &"猫".repeat(1_400));
    assert_eq!(tail.len(), 4_095);
    assert!(tail.chars().all(|c| c == '猫'));
}
