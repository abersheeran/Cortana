use std::collections::BTreeMap;
#[cfg(unix)]
use std::{fs, os::unix::fs::PermissionsExt};

#[cfg(unix)]
use rmcp::model::CallToolResponse;
#[cfg(unix)]
use serde_json::Map;
#[cfg(unix)]
use tokio::io::AsyncBufReadExt;

use super::*;
#[cfg(unix)]
use crate::{
    catalog,
    connect::{Changes, Connection, Connector, Transports},
    credentials::Credentials,
    render,
    testing::TempDir,
};
use crate::{
    connect::Watcher,
    testing::{server, transport},
};

/// A pre-2026 stdio server in `sh`: it rejects `server/discover`, so the client falls back to
/// `initialize`, then answers `tools/list` and `tools/call`. Its grandchild keeps the pipes
/// open until `terminate` stops the group.
#[cfg(unix)]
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

#[cfg(unix)]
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
#[cfg(unix)]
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
#[cfg(unix)]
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

fn extension_config(args: &[&str], extension: Option<&str>, target: Option<&str>) -> ServerConfig {
    let mut config = server("edge");
    config.sites = true;
    config.transport = transport(args);
    let Transport::Stdio { env, .. } = &mut config.transport else {
        unreachable!();
    };
    if let Some(value) = extension {
        env.insert("PLAYWRIGHT_MCP_EXTENSION".into(), value.into());
    }
    if let Some(target) = target {
        env.insert(EXECUTABLE_PATH.into(), target.into());
    }
    config
}

#[test]
fn extension_mode_uses_effective_arguments_and_truthy_environment() {
    for (args, env, expected) in [
        (&["--extension"][..], None, true),
        (&["--", "--extension"], None, false),
        (&["--extension"], Some("no"), true),
        (&[], Some("1"), true),
        (&[], Some("TrUe"), true),
        (&["--", "--extension"], Some("YeS"), true),
        (&[], Some("true "), false),
        (&[], Some("false"), false),
        (&[], Some(""), false),
    ] {
        let mut config = extension_config(args, env, None);
        assert_eq!(
            is_playwright_extension(&config),
            expected,
            "{args:?} {env:?}"
        );
        config.sites = false;
        assert!(!is_playwright_extension(&config));
    }
    let mut config = extension_config(&[], None, None);
    config.transport = Transport::Http {
        url: "https://mcp.test/".into(),
        headers: BTreeMap::new(),
        auth: crate::HttpAuth::None,
    };
    assert!(!is_playwright_extension(&config));
}

#[cfg(unix)]
#[test]
fn browser_window_launchers_quote_targets_and_preserve_arguments() {
    let dir = TempDir::new();
    let launchers_dir = dir.path("mcp-launchers");
    let targets =
        ["fake Edge's browser", "second browser", "env browser"].map(|name| dir.path(name));
    fs::create_dir_all(targets[0].parent().unwrap()).unwrap();
    for target in &targets {
        files::replace_private_executable(target, b"#!/bin/sh\nprintf '%s\\n' \"$0\" \"$@\"\n")
            .unwrap();
    }
    let [first, second, env_target] = targets.each_ref().map(|path| path.to_str().unwrap());
    let config = extension_config(
        &[
            "--extension",
            "--executable-path",
            first,
            &format!("--executable-path={second}"),
            &format!("--executable-path={first}"),
            "--",
            "--executable-path",
            first,
        ],
        None,
        Some(env_target),
    );
    let original = config.transport.clone();
    let hash = catalog::config_hash(&original);
    let spawn = extension_window_transport(&config, &launchers_dir)
        .unwrap()
        .unwrap();
    assert_eq!(
        extension_window_transport(&config, &launchers_dir)
            .unwrap()
            .unwrap(),
        spawn
    );
    assert_eq!(config.transport, original);
    assert_eq!(catalog::config_hash(&config.transport), hash);

    let Transport::Stdio { args, env, .. } = spawn else {
        panic!("expected stdio");
    };
    let wrappers = [
        "edge-browser-window.sh",
        "edge-browser-window-2.sh",
        "edge-browser-window-env.sh",
    ]
    .map(|name| launchers_dir.join(name));
    assert_eq!(args[0..2], ["--extension", "--executable-path"]);
    assert_eq!(Path::new(&args[2]), wrappers[0]);
    assert_eq!(
        args[3],
        format!("--executable-path={}", wrappers[1].display())
    );
    assert_eq!(
        args[4],
        format!("--executable-path={}", wrappers[0].display())
    );
    assert_eq!(args[5..], ["--", "--executable-path", first]);
    assert_eq!(Path::new(&env[EXECUTABLE_PATH]), wrappers[2]);
    assert_eq!(fs::read_dir(&launchers_dir).unwrap().count(), 3);
    assert_eq!(
        fs::metadata(launchers_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );

    for (wrapper, target) in wrappers.iter().zip([first, second, env_target]) {
        assert_eq!(
            fs::metadata(wrapper).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for (args, expected) in [
            (
                &["has spaces", "isn't a flag"][..],
                format!("{target}\n--new-window\nhas spaces\nisn't a flag\n"),
            ),
            (
                &["has spaces", "--new-window", ""][..],
                format!("{target}\nhas spaces\n--new-window\n\n"),
            ),
        ] {
            let output = std::process::Command::new(wrapper)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
        }
    }
}

#[cfg(unix)]
#[test]
fn launcher_setup_skips_ineligible_servers_and_invalid_paths() {
    let dir = TempDir::new();
    let launchers_dir = dir.path("mcp-launchers");
    let mut disabled = extension_config(&["--extension"], None, Some("valid"));
    disabled.sites = false;
    for config in [
        disabled,
        extension_config(
            &["--executable-path=/fake", "--", "--extension"],
            None,
            Some("valid"),
        ),
        extension_config(
            &[
                "--extension",
                "--executable-path=",
                "--",
                "--executable-path=/fake",
            ],
            None,
            Some("bad\0path"),
        ),
        extension_config(
            &["--extension", "--executable-path", "--", "/fake"],
            None,
            Some(""),
        ),
    ] {
        assert_eq!(
            extension_window_transport(&config, &launchers_dir).unwrap(),
            None
        );
        assert!(!launchers_dir.exists());
    }

    let config = extension_config(
        &["--", "--executable-path=/fake"],
        Some("yes"),
        Some("env browser"),
    );
    let Transport::Stdio { args, env, .. } = extension_window_transport(&config, &launchers_dir)
        .unwrap()
        .unwrap()
    else {
        panic!("expected stdio");
    };
    assert_eq!(args, ["--", "--executable-path=/fake"]);
    assert_eq!(
        Path::new(&env[EXECUTABLE_PATH]),
        launchers_dir.join("edge-browser-window.sh")
    );
    assert!(Path::new(&env[EXECUTABLE_PATH]).is_file());
    let config = extension_config(
        &["--extension", "--executable-path", "env browser"],
        None,
        Some("env browser"),
    );
    let Transport::Stdio { args, env, .. } = extension_window_transport(&config, &launchers_dir)
        .unwrap()
        .unwrap()
    else {
        panic!("expected stdio");
    };
    assert_eq!(args[2], env[EXECUTABLE_PATH]);
    assert_eq!(fs::read_dir(launchers_dir).unwrap().count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn stdio_connect_passes_wrapped_paths_and_falls_back_on_io_errors() {
    for blocked in [false, true] {
        let dir = TempDir::new();
        let launchers_dir = dir.path("mcp-launchers");
        if blocked {
            fs::create_dir_all(launchers_dir.parent().unwrap()).unwrap();
            fs::write(&launchers_dir, "file blocking the launcher directory").unwrap();
        }
        let connector = Transports {
            credentials: Arc::new(Credentials::new(dir.path("credentials.json"))),
            launchers_dir: launchers_dir.clone(),
        };
        let mut config = extension_config(&[], None, None);
        config.transport = sh("printf '%s' \"$2\" >&2; exit 3");
        let Transport::Stdio { args, .. } = &mut config.transport else {
            unreachable!();
        };
        args.extend(["fake-mcp", "--extension", "--executable-path=/fake"].map(str::to_owned));
        let expected = if blocked {
            "--executable-path=/fake".to_owned()
        } else {
            format!(
                "--executable-path={}",
                launchers_dir.join("edge-browser-window.sh").display()
            )
        };
        let attempt = time::timeout(
            Duration::from_secs(10),
            connector.connect(&config, Changes::default()),
        );
        let Err(error) = attempt.await.unwrap() else {
            panic!("the fake server should exit after printing its argument");
        };
        assert_eq!(error.stderr, expected);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn companion_scrubs_extension_env_inherited_from_parent_process() {
    // Use `env` wrapper via a direct child script that prints PLAYWRIGHT_MCP_EXTENSION_TOKEN
    // if inherited; start_with(..., true) must remove it even without touching the server's env map.
    let dir = TempDir::new();
    let probe = dir.path("probe.sh");
    fs::create_dir_all(probe.parent().unwrap()).unwrap();
    fs::write(
        &probe,
        "#!/bin/sh\nprintf 'tok=%s;ext=%s' \"${PLAYWRIGHT_MCP_EXTENSION_TOKEN:-}\" \"${PLAYWRIGHT_MCP_EXTENSION:-}\" >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o700)).unwrap();

    // Inject a canary in this test's env (unique to Playwright extension vars, not used by other tests).
    // SAFETY: test-only env check, restored immediately after spawn attempt.
    unsafe {
        std::env::set_var("PLAYWRIGHT_MCP_EXTENSION_TOKEN", "canary-parent-token");
        std::env::set_var("PLAYWRIGHT_MCP_EXTENSION", "1");
    }
    let server: ServerName = "edge".parse().unwrap();
    let transport = Transport::Stdio {
        command: probe,
        args: Vec::new(),
        env: BTreeMap::new(),
        cwd: None,
    };
    let scrubbed = time::timeout(
        Duration::from_secs(10),
        StdioProcess::start_with(&server, &transport, Watcher::default(), true),
    )
    .await
    .unwrap();
    let inherited = time::timeout(
        Duration::from_secs(10),
        StdioProcess::start_with(&server, &transport, Watcher::default(), false),
    )
    .await
    .unwrap();
    unsafe {
        std::env::remove_var("PLAYWRIGHT_MCP_EXTENSION_TOKEN");
        std::env::remove_var("PLAYWRIGHT_MCP_EXTENSION");
    }
    assert_eq!(scrubbed.err().unwrap().stderr, "tok=;ext=");
    assert_eq!(
        inherited.err().unwrap().stderr,
        "tok=canary-parent-token;ext=1"
    );
}

#[cfg(unix)]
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

#[cfg(unix)]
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

#[cfg(unix)]
#[tokio::test]
async fn terminating_a_group_stops_its_grandchildren() {
    let pgid = group("sleep 30 & sleep 30 &").await;
    assert!(signal(pgid, "0").await);
    terminate_group(pgid).await;
    assert!(gone(pgid, Duration::from_secs(2)).await);
}

#[cfg(unix)]
#[tokio::test]
async fn terminating_kills_a_group_that_ignores_sigterm() {
    let pgid = group("trap '' TERM; sleep 30 &").await;
    let started = time::Instant::now();
    terminate_group(pgid).await;
    assert!(started.elapsed() >= TERM_GRACE);
    assert!(gone(pgid, Duration::from_secs(2)).await);
}

#[cfg(unix)]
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
