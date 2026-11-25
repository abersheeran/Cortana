//! Real stdio servers. This test binary is its own MCP server: started with [`SERVE`] set, it
//! runs only [`serves_stdio_when_asked`], which speaks MCP on stdin and stdout.
#![cfg(unix)]

use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use cortana_core::{BoxError, InMemoryTapeStore, RunContext, Tape, ToolCall, ToolContext};
use cortana_mcp::{Approval, ApprovalRequest, Mcp, McpConfig, Owner, ServerConfig, Transport};
use serde_json::{Value, json};

/// Set for a child that should serve MCP instead of running tests.
const SERVE: &str = "CORTANA_MCP_TEST_SERVER";
/// Set alongside [`SERVE`] for a server that writes [`CRASH_MARKER`] to stderr and exits 1.
const CRASH: &str = "CORTANA_MCP_TEST_CRASH";
/// A file each server start appends `<server pid> <background pid>` to.
const LOG: &str = "CORTANA_MCP_TEST_LOG";
const CRASH_MARKER: &str = "stdio-test: TEST_TOKEN is not set";
/// What the `fail` tool answers, flagged `isError`.
const FAILURE: &str = "fail always fails";
/// The resource on the first page of the listing.
const TODAY: &str = "test://notes/today";
/// The resource on the second page, a PNG header.
const LOGO: &str = "test://files/logo.png";

/// The server side. A normal test run sets no [`SERVE`], so this returns at once.
#[test]
fn serves_stdio_when_asked() {
    if env::var_os(SERVE).is_none() {
        return;
    }
    if env::var_os(CRASH).is_some() {
        let _ = writeln!(io::stderr(), "{CRASH_MARKER}");
        process::exit(1);
    }
    serve();
    process::exit(0);
}

/// Newline-delimited JSON-RPC 2.0 with the pre-2026 `initialize` lifecycle, two tools, two
/// pages of resources, a resource template, and a prompt, until stdin closes. A background `sleep` in the server's process group outlives the
/// server unless the client stops the whole group.
fn serve() {
    // `sh` exits at once, so init adopts and later reaps the `sleep`.
    let background = Command::new("sh")
        .args(["-c", "sleep 30 </dev/null >/dev/null 2>&1 & echo $!"])
        .output()
        .expect("sh runs");
    let background = String::from_utf8(background.stdout).expect("a pid");
    if let Some(log) = env::var_os(LOG) {
        let mut log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .expect("the spawn log opens");
        writeln!(log, "{} {}", process::id(), background.trim()).expect("the spawn log is written");
    }
    let mut stdout = io::stdout().lock();
    // libtest has already written "running 1 test" and, with one thread, an unterminated
    // "test serves_stdio_when_asked ... ". Ending that line lets rmcp drop it as unparsable.
    stdout.write_all(b"\n").expect("stdout is open");
    for line in io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        // Notifications, such as `notifications/initialized`, get no reply.
        let Some(id) = message.get("id").cloned() else {
            continue;
        };
        let reply = match answer(&message) {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err((code, text)) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": text}})
            }
        };
        writeln!(stdout, "{reply}")
            .and_then(|()| stdout.flush())
            .expect("stdout is open");
    }
}

/// The result of one request, or a JSON-RPC error code and message.
fn answer(request: &Value) -> Result<Value, (i64, String)> {
    let params = &request["params"];
    match request["method"].as_str().unwrap_or_default() {
        "initialize" => Ok(json!({
            "protocolVersion": params["protocolVersion"],
            "capabilities": {"tools": {}, "resources": {}, "prompts": {}},
            "serverInfo": {"name": "stdio-test", "version": "0.1.0"},
        })),
        "tools/list" => Ok(json!({"tools": [
            {
                "name": "echo",
                "description": "Echo the text back.",
                "inputSchema": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                },
            },
            {"name": "fail", "description": "Always fail.", "inputSchema": {"type": "object"}},
        ]})),
        "tools/call" => match params["name"].as_str() {
            Some("echo") => match params["arguments"]["text"].as_str() {
                Some(text) => Ok(text_result(text, false)),
                None => Err((-32602, "echo needs a string `text`".to_owned())),
            },
            Some("fail") => Ok(text_result(FAILURE, true)),
            other => Err((-32602, format!("unknown tool {other:?}"))),
        },
        "resources/list" => match params["cursor"].as_str() {
            None => Ok(json!({
                "resources": [{"uri": TODAY, "name": "today", "mimeType": "text/plain", "size": 5}],
                "nextCursor": "2",
            })),
            Some("2") => Ok(json!({
                "resources": [{"uri": LOGO, "name": "logo", "mimeType": "image/png"}],
            })),
            Some(other) => Err((-32602, format!("unknown cursor {other}"))),
        },
        "resources/templates/list" => Ok(json!({"resourceTemplates": [
            {"uriTemplate": "test://week/{week}", "name": "week", "description": "One week."},
        ]})),
        "resources/read" => {
            let uri = params["uri"].as_str().unwrap_or_default();
            let content = match uri {
                TODAY => json!({"uri": uri, "mimeType": "text/plain", "text": "hello"}),
                LOGO => json!({"uri": uri, "mimeType": "image/png", "blob": "iVBORw=="}),
                _ => match uri.strip_prefix("test://week/") {
                    Some(week) => json!({"uri": uri, "text": format!("week {week}")}),
                    None => return Err((-32002, format!("no resource {uri}"))),
                },
            };
            Ok(json!({"contents": [content]}))
        }
        "prompts/list" => Ok(json!({"prompts": [{
            "name": "greet",
            "description": "Greet someone.",
            "arguments": [{"name": "who", "required": true}],
        }]})),
        "prompts/get" => match params["name"].as_str() {
            Some("greet") => {
                let who = params["arguments"]["who"].as_str().unwrap_or("nobody");
                Ok(json!({"messages": [
                    {"role": "user", "content": {"type": "text", "text": format!("Say hi to {who}")}},
                ]}))
            }
            other => Err((-32602, format!("unknown prompt {other:?}"))),
        },
        // Including `server/discover`: a correlated error makes rmcp fall back to `initialize`.
        method => Err((-32601, format!("Method not found: {method}"))),
    }
}

fn text_result(text: &str, is_error: bool) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

/// Whether this process is a server child. Client tests return early in one, so a child that
/// somehow runs them cannot spawn servers of its own.
fn serving() -> bool {
    env::var_os(SERVE).is_some()
}

/// A directory under the system temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(test: &str) -> Self {
        let path = env::temp_dir().join(format!("cortana-mcp-stdio-{}-{test}", process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("the temp dir is created");
        Self(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Allows every call and records what it was asked and told.
#[derive(Default)]
struct Allow {
    asked: Mutex<Vec<String>>,
    notes: Mutex<Vec<String>>,
}

#[async_trait]
impl Owner for Allow {
    async fn approve(&self, _run: &RunContext, request: &ApprovalRequest<'_>) -> Approval {
        let name = request.target.name.to_owned();
        self.asked.lock().unwrap().push(name);
        Approval::Allow
    }

    async fn notify(&self, _run: &RunContext, text: &str) -> Result<(), BoxError> {
        self.notes.lock().unwrap().push(text.to_owned());
        Ok(())
    }
}

/// A server that re-runs this binary with only [`serves_stdio_when_asked`] selected.
fn server(name: &str, extra_env: &[(&str, &str)]) -> ServerConfig {
    let mut vars = BTreeMap::from([(SERVE.to_owned(), "1".to_owned())]);
    for &(key, value) in extra_env {
        vars.insert(key.to_owned(), value.to_owned());
    }
    let transport = Transport::Stdio {
        command: env::current_exe().expect("the test binary has a path"),
        args: [
            "serves_stdio_when_asked",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ]
        .map(String::from)
        .to_vec(),
        env: vars,
        cwd: None,
    };
    let mut config = ServerConfig::new(name.parse().expect("a valid server name"), transport);
    config.startup_timeout = Duration::from_secs(5);
    config.call_timeout = Duration::from_secs(5);
    config
}

fn open(dir: &TempDir, server: ServerConfig, owner: Arc<Allow>) -> Mcp {
    let config = McpConfig {
        servers: vec![server],
        catalog_path: dir.path("catalog.json"),
        approvals_path: dir.path("approvals.json"),
        resources_dir: dir.path("resources"),
        credentials_path: dir.path("credentials.json"),
        ..McpConfig::default()
    };
    Mcp::open(config, owner).expect("the gateway opens")
}

/// Runs the meta-tool called `name`, with its error as text.
async fn run(mcp: &Mcp, name: &str, args: Value) -> Result<String, String> {
    let tool = mcp
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == name)
        .expect("the meta-tool exists");
    let ctx = ToolContext {
        run: RunContext {
            run_id: "run".to_owned(),
            tape: Tape::new("stdio", Arc::new(InMemoryTapeStore::default())),
            state: Arc::default(),
            step: 1,
        },
        call: ToolCall {
            id: "call".to_owned(),
            name: name.to_owned(),
            arguments: Value::Null,
        },
    };
    tool.call(&ctx, args)
        .await
        .map_err(|error| error.to_string())
}

/// `(server pid, background pid)` of every server start, in order.
fn spawns(log: &Path) -> Vec<(u32, u32)> {
    let Ok(text) = fs::read_to_string(log) else {
        return Vec::new();
    };
    text.lines()
        .map(|line| {
            let (server, background) = line.split_once(' ').expect("two pids");
            (server.parse().unwrap(), background.parse().unwrap())
        })
        .collect()
}

/// `kill -0`: whether a process exists, or a process group for a negative `target`.
fn exists(target: &str) -> bool {
    Command::new("kill")
        .args(["-s", "0", "--", target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("kill runs")
        .success()
}

/// Whether `target` stops existing within 2 s, the time a reaper may take.
async fn gone(target: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !exists(target) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn a_real_server_is_spawned_searched_called_and_shut_down() {
    if serving() {
        return;
    }
    let dir = TempDir::new("echo");
    let log = dir.path("spawns.log");
    let log_var = log.to_str().expect("the temp dir path is UTF-8");
    let owner = Arc::new(Allow::default());
    let mcp = open(&dir, server("test", &[(LOG, log_var)]), owner.clone());

    assert_eq!(mcp.tools().len(), 3);
    assert!(spawns(&log).is_empty(), "opening starts no process");
    assert_eq!(mcp.status().servers[0].state, "idle");

    let echoed = run(
        &mcp,
        "mcp_call",
        json!({"name": "test__echo", "arguments": {"text": "hello over stdio"}}),
    )
    .await;
    assert_eq!(echoed.as_deref(), Ok("hello over stdio"));
    let started = spawns(&log);
    let [(pid, background)] = started[..] else {
        panic!("one server start, got {started:?}");
    };
    let status = mcp.status();
    assert_eq!(status.servers[0].state, "ready");
    assert_eq!(status.servers[0].protocol.as_deref(), Some("2025-11-25"));
    assert_eq!(status.servers[0].tools, 2);

    let found = run(&mcp, "mcp_search", json!({"query": "echo"})).await;
    let found = found.expect("search succeeds");
    assert!(found.contains("test__echo"), "{found}");
    assert_eq!(spawns(&log), started, "search reuses the connection");

    let failed = run(&mcp, "mcp_call", json!({"name": "test__fail"})).await;
    assert_eq!(failed, Err(FAILURE.to_owned()));
    assert_eq!(*owner.asked.lock().unwrap(), ["echo", "fail"]);
    assert!(owner.notes.lock().unwrap().is_empty());

    let group = format!("-{pid}");
    let targets = [pid.to_string(), background.to_string(), group];
    for target in &targets {
        assert!(exists(target), "{target} runs before shutdown");
    }
    mcp.shutdown().await;
    for target in &targets {
        assert!(
            gone(target).await,
            "{target} is still running after shutdown"
        );
    }
    assert_eq!(mcp.status().servers[0].state, "idle");

    let found = run(&mcp, "mcp_search", json!({"query": "echo"})).await;
    let found = found.expect("search succeeds from the cache");
    assert!(found.contains("test__echo"), "{found}");
    assert_eq!(spawns(&log), started, "a cached search starts no process");
}

#[tokio::test]
async fn a_real_server_serves_resources_and_prompts() {
    if serving() {
        return;
    }
    let dir = TempDir::new("resources");
    let owner = Arc::new(Allow::default());
    let mcp = open(&dir, server("test", &[]), owner.clone());

    let search = json!({"kind": "resource", "query": "test"});
    let found = run(&mcp, "mcp_search", search)
        .await
        .expect("search succeeds");
    for line in [
        "- test://notes/today \"today\" text/plain ~1 KB",
        "- test://files/logo.png \"logo\" image/png",
        "- template test://week/{week} \"week\" — One week.",
    ] {
        assert!(found.contains(line), "{line} in {found}");
    }

    let read = |uri: &str| run(&mcp, "mcp_read", json!({"server": "test", "uri": uri}));
    assert_eq!(read(TODAY).await.as_deref(), Ok("hello"));
    assert_eq!(read("test://week/42").await.as_deref(), Ok("week 42"));
    assert_eq!(*owner.asked.lock().unwrap(), ["test://week/42"]);
    let saved = read(LOGO).await.expect("the logo is saved");
    let (path, _) = saved
        .strip_prefix("binary resource written to ")
        .and_then(|rest| rest.split_once(" ("))
        .expect("a saved path");
    assert_eq!(fs::read(path).expect("the file exists"), b"\x89PNG");
    let missing = read("test://nope").await.unwrap_err();
    assert_eq!(missing, "Mcp error: -32002: no resource test://nope");

    let prompts = mcp.prompts(None).await.expect("prompts list");
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].name, "greet");
    assert!(prompts[0].arguments[0].required);
    let arguments = BTreeMap::from([("who".to_owned(), "Ada".to_owned())]);
    let text = mcp.render_prompt("test", "greet", arguments).await;
    let text = text.expect("the prompt renders");
    assert!(text.ends_with("\n> user: Say hi to Ada"), "{text}");
    mcp.shutdown().await;
}

#[tokio::test]
async fn a_server_that_exits_reports_its_stderr_tail() {
    if serving() {
        return;
    }
    let dir = TempDir::new("crash");
    let mcp = open(&dir, server("crash", &[(CRASH, "1")]), Arc::default());

    let args = json!({"name": "crash__echo", "arguments": {"text": "hi"}});
    let error = run(&mcp, "mcp_call", args).await.unwrap_err();
    assert!(
        error.starts_with("MCP server 'crash' is unavailable: MCP handshake failed: "),
        "{error}"
    );
    assert!(
        error.ends_with(&format!("\nServer stderr:\n{CRASH_MARKER}")),
        "{error}"
    );
    assert_eq!(mcp.status().servers[0].state, "failed");
    mcp.shutdown().await;
}
