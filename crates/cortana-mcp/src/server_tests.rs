use std::collections::BTreeMap;

use rmcp::model::{CallToolResponse, CallToolResult, ContentBlock};
use serde_json::json;

use super::*;
use crate::{
    config::Transport,
    render,
    testing::{FakeConnector, TempDir},
};

const STDERR: &str = "\nServer stderr:\nfake stderr";

struct Fixture {
    // Kept so the catalog directory outlives the server.
    _dir: TempDir,
    connector: Arc<FakeConnector>,
    server: Server,
}

fn config() -> ServerConfig {
    let transport = Transport::Stdio {
        command: "fake-mcp".into(),
        args: Vec::new(),
        env: BTreeMap::new(),
        cwd: None,
    };
    ServerConfig::new("fake".parse().unwrap(), transport)
}

fn fixture_with(edit: impl FnOnce(&mut ServerConfig)) -> Fixture {
    let dir = TempDir::new();
    let catalog = Arc::new(CatalogStore::open(dir.path("catalog.json")).unwrap());
    let connector = FakeConnector::new(&["search", "fetch"]);
    let mut config = config();
    edit(&mut config);
    let server = Server::new(config, catalog, connector.clone());
    Fixture {
        _dir: dir,
        connector,
        server,
    }
}

fn fixture() -> Fixture {
    fixture_with(|_| {})
}

fn error_text<T>(result: Result<T, BoxError>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(error) => error.to_string(),
    }
}

fn completed(response: CallToolResponse) -> String {
    let CallToolResponse::Complete(result) = response else {
        panic!("expected a complete result");
    };
    render::render_call_result(&result).unwrap()
}

#[test]
fn backoff_doubles_up_to_a_minute() {
    let waits = (1..=8).map(|n| backoff(n).as_secs()).collect::<Vec<_>>();
    assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60]);
    assert_eq!(backoff(0), Duration::from_secs(1));
    assert_eq!(backoff(64), MAX_BACKOFF);
    assert_eq!(backoff(u32::MAX), MAX_BACKOFF);
}

#[tokio::test]
async fn new_does_not_connect() {
    let Fixture {
        connector, server, ..
    } = fixture();
    assert_eq!(connector.connects(), 0);
    assert_eq!(
        server.status(),
        StatusSnapshot {
            state: "idle",
            tools: 0,
            protocol: None,
            last_error: None,
            denied: false,
            retry_in: None,
            idle: None,
            fetched_at: None,
            changed: false,
            expired: false,
        }
    );
}

#[tokio::test]
async fn new_shows_the_cached_listing_of_the_same_transport() {
    let dir = TempDir::new();
    let catalog = Arc::new(CatalogStore::open(dir.path("catalog.json")).unwrap());
    let entry = |config_hash: String| ServerEntry {
        config_hash,
        fetched_at: 1_764_000_000_000,
        expires_at: None,
        protocol: Some("2025-11-25".into()),
        server_info: None,
        instructions: None,
        tools: vec![json!({"name": "a"}), json!({"name": "b"})],
        prompts: Vec::new(),
        resource_templates: Vec::new(),
        has_resources: false,
    };
    let connector = FakeConnector::new(&[]);
    let config = config();

    catalog.put("fake", entry(catalog::config_hash(&config.transport)));
    let cached = Server::new(config.clone(), catalog.clone(), connector.clone()).status();
    assert_eq!(
        (cached.tools, cached.fetched_at),
        (2, Some(1_764_000_000_000))
    );

    catalog.put("fake", entry("other".into()));
    let stale = Server::new(config, catalog, connector.clone()).status();
    assert_eq!((stale.tools, stale.fetched_at), (0, None));
    assert_eq!(connector.connects(), 0);
}

#[tokio::test]
async fn first_use_connects_once_and_writes_the_catalog() {
    let Fixture {
        _dir: dir,
        connector,
        server,
    } = fixture();
    drop(server.ensure_ready().await.unwrap());
    drop(server.ensure_ready().await.unwrap());
    assert_eq!(connector.connects(), 1);

    let status = server.status();
    assert_eq!(status.state, "ready");
    assert_eq!(status.tools, 2);
    assert_eq!(status.protocol.as_deref(), Some("2025-11-25"));
    assert!(status.fetched_at.is_some());

    // The flush reached the disk: a fresh store reads the same entry.
    let saved = CatalogStore::open(dir.path("catalog.json"))
        .unwrap()
        .get("fake")
        .unwrap();
    let names = saved
        .tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["fetch", "search"]);
    assert_eq!(saved.config_hash, catalog::config_hash(&config().transport));
    assert_eq!(saved.protocol.as_deref(), Some("2025-11-25"));
    assert_eq!(saved.instructions.as_deref(), Some("A fake server."));
    assert_eq!(
        saved.server_info,
        Some(json!({"name": "fake", "version": "1.0.0"}))
    );
    assert_eq!(Some(saved.fetched_at), status.fetched_at);
}

#[tokio::test]
async fn concurrent_first_uses_share_one_connect() {
    let Fixture {
        connector, server, ..
    } = fixture();
    connector.hold(true);
    let release = async {
        connector.entered.notified().await;
        connector.release.notify_one();
    };
    let (first, second, ()) = tokio::join!(server.ensure_ready(), server.ensure_ready(), release);
    assert!(first.is_ok() && second.is_ok());
    assert_eq!(connector.connects(), 1);
}

#[tokio::test]
async fn status_never_waits_for_a_connect() {
    let Fixture {
        connector, server, ..
    } = fixture();
    connector.hold(true);
    let check = async {
        connector.entered.notified().await;
        assert!(
            server.state.try_lock().is_err(),
            "the connect holds the lock"
        );
        assert_eq!(server.status().state, "connecting");
        connector.release.notify_one();
    };
    let (result, ()) = tokio::join!(server.ensure_ready(), check);
    assert!(result.is_ok());
    assert_eq!(server.status().state, "ready");
}

#[tokio::test]
async fn a_cancelled_connect_restores_the_status() {
    let Fixture {
        connector, server, ..
    } = fixture();
    connector.hold(true);
    tokio::select! {
        _ = server.ensure_ready() => panic!("the connect is held"),
        () = connector.entered.notified() => {}
    }
    assert_eq!(server.status().state, "idle");

    connector.hold(false);
    assert!(server.ensure_ready().await.is_ok());
    assert_eq!(connector.connects(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_failed_server_waits_out_its_backoff() {
    let Fixture {
        connector, server, ..
    } = fixture();
    connector.fail(Some("no token"));
    let first = error_text(server.ensure_ready().await);
    assert_eq!(
        first,
        format!("MCP server 'fake' is unavailable: no token. Retrying after 1 s.{STDERR}")
    );

    // Inside the window: fail fast without connecting.
    time::advance(Duration::from_millis(500)).await;
    let waiting = error_text(server.ensure_ready().await);
    assert!(waiting.contains("Retrying after 1 s."), "{waiting}");
    assert_eq!(connector.connects(), 1);
    let status = server.status();
    assert_eq!(status.state, "failed");
    assert_eq!(status.last_error.as_deref(), Some("no token"));
    assert_eq!(status.retry_in, Some(Duration::from_millis(500)));

    // At the end of the window: try again, and back off longer.
    time::advance(Duration::from_millis(500)).await;
    let second = error_text(server.ensure_ready().await);
    assert!(second.contains("Retrying after 2 s."), "{second}");
    assert_eq!(connector.connects(), 2);
}

#[tokio::test(start_paused = true)]
async fn each_failure_doubles_the_wait_up_to_a_minute() {
    let Fixture {
        connector, server, ..
    } = fixture();
    connector.fail(Some("no token"));
    for (attempt, wait) in [1, 2, 4, 8, 16, 32, 60, 60].into_iter().enumerate() {
        let error = error_text(server.ensure_ready().await);
        assert!(
            error.contains(&format!("Retrying after {wait} s.")),
            "{error}"
        );
        assert_eq!(connector.connects(), attempt + 1);
        time::advance(Duration::from_secs(wait)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_retry_after_the_window_can_succeed() {
    let Fixture {
        connector, server, ..
    } = fixture();
    connector.fail(Some("no token"));
    assert!(server.ensure_ready().await.is_err());
    connector.fail(None);
    time::advance(Duration::from_secs(1)).await;
    assert!(server.ensure_ready().await.is_ok());
    let status = server.status();
    assert_eq!(status.state, "ready");
    assert_eq!((status.last_error, status.retry_in), (None, None));
}

#[tokio::test(start_paused = true)]
async fn a_slow_start_times_out() {
    let Fixture {
        connector, server, ..
    } = fixture();
    connector.hold(true);
    let error = error_text(server.ensure_ready().await);
    assert_eq!(
        error,
        "MCP server 'fake' is unavailable: did not start within 30 s. Retrying after 1 s."
    );
    assert_eq!(server.status().state, "failed");
}

#[tokio::test(start_paused = true)]
async fn an_idle_connection_closes_and_reconnects() {
    let Fixture {
        connector, server, ..
    } = fixture();
    drop(server.ensure_ready().await.unwrap());
    time::advance(Duration::from_secs(10 * 60)).await;
    assert_eq!(server.status().idle, Some(Duration::from_secs(10 * 60)));
    assert!(!server.reap(Instant::now()).await, "only past the timeout");

    time::advance(Duration::from_millis(1)).await;
    assert!(server.reap(Instant::now()).await);
    assert!(connector.link(0).terminated());
    let status = server.status();
    assert_eq!((status.state, status.idle), ("idle", None));
    assert!(!server.reap(Instant::now()).await, "nothing left to close");

    drop(server.ensure_ready().await.unwrap());
    assert_eq!(connector.connects(), 2);
    assert!(!connector.link(1).terminated());
}

#[tokio::test(start_paused = true)]
async fn a_connection_in_use_is_not_reaped() {
    let Fixture {
        connector, server, ..
    } = fixture();
    let guard = server.ensure_ready().await.unwrap();
    time::advance(Duration::from_secs(60 * 60)).await;
    assert_eq!(server.status().idle, None);
    assert!(!server.reap(Instant::now()).await);

    // Finishing the use restarts the idle timer.
    drop(guard);
    assert_eq!(server.status().idle, Some(Duration::ZERO));
    time::advance(Duration::from_secs(10 * 60) + Duration::from_millis(1)).await;
    assert!(server.reap(Instant::now()).await);
    assert!(connector.link(0).terminated());
}

#[tokio::test(start_paused = true)]
async fn without_an_idle_timeout_nothing_is_reaped() {
    let Fixture { server, .. } = fixture_with(|config| config.idle_timeout = None);
    drop(server.ensure_ready().await.unwrap());
    time::advance(Duration::from_secs(24 * 60 * 60)).await;
    assert!(!server.reap(Instant::now()).await);
    assert_eq!(server.status().state, "ready");
}

#[tokio::test]
async fn a_tool_call_goes_through_the_connection() {
    let Fixture { server, .. } = fixture();
    let response = server
        .call_tool("search", Map::new(), None, None)
        .await
        .unwrap();
    assert_eq!(completed(response), "called search");
}

#[tokio::test(start_paused = true)]
async fn a_connection_lost_mid_call_marks_the_server_failed() {
    let Fixture {
        connector, server, ..
    } = fixture();
    drop(server.ensure_ready().await.unwrap());
    connector.link(0).lose();

    let lost = error_text(server.call_tool("search", Map::new(), None, None).await);
    assert_eq!(
        lost,
        format!(
            "connection to 'fake' was lost during the call; it may or may not have \
             completed{STDERR}"
        )
    );
    assert!(connector.link(0).terminated());
    let status = server.status();
    assert_eq!(status.state, "failed");
    assert_eq!(
        status.last_error.as_deref(),
        Some("the connection was lost")
    );
    assert_eq!(status.retry_in, Some(Duration::from_secs(1)));

    let waiting = error_text(server.call_tool("search", Map::new(), None, None).await);
    assert_eq!(
        waiting,
        format!(
            "MCP server 'fake' is unavailable: the connection was lost. Retrying after 1 s.\
             {STDERR}"
        )
    );
    assert_eq!(connector.connects(), 1);

    time::advance(Duration::from_secs(1)).await;
    let response = server
        .call_tool("search", Map::new(), None, None)
        .await
        .unwrap();
    assert_eq!(completed(response), "called search");
    assert_eq!(connector.connects(), 2);
}

#[tokio::test]
async fn a_server_error_keeps_the_connection() {
    let Fixture {
        connector, server, ..
    } = fixture();
    let error = server
        .call_tool("invalid", Map::new(), None, None)
        .await
        .unwrap_err();
    assert!(!connect::is_lost(&error));
    assert!(error.to_string().contains("bad arguments"), "{error}");
    assert_eq!(server.status().state, "ready");
    assert!(!connector.link(0).terminated());
    assert_eq!(connector.connects(), 1);
}

const PAGE_URL: &str = "https://x.com/page";

fn page_fixture() -> Fixture {
    let fixture = fixture_with(|config| config.sites = true);
    fixture.connector.offer(|offer| {
        offer.results.insert(
            "navigate".into(),
            CallToolResult::error(vec![ContentBlock::text(format!(
                "### Error\nNavigation did not finish\n### Page\n- Page URL: {PAGE_URL}"
            ))]),
        );
    });
    fixture
}

#[tokio::test(start_paused = true)]
async fn page_from_an_error_result_stays_until_the_connection_closes() {
    let Fixture {
        connector, server, ..
    } = page_fixture();
    let response = server
        .call_tool("navigate", Map::new(), None, None)
        .await
        .unwrap();
    assert!(
        matches!(response, CallToolResponse::Complete(result) if result.is_error == Some(true))
    );
    server
        .call_tool("search", Map::new(), None, None)
        .await
        .unwrap();
    assert_eq!(server.current_page().await.unwrap().1, PAGE_URL);

    time::advance(Duration::from_secs(10 * 60 + 1)).await;
    assert!(server.reap(Instant::now()).await);
    assert!(server.current_page().await.is_none());
    drop(server.ensure_ready().await.unwrap());
    assert!(server.current_page().await.is_none());

    server
        .call_tool("navigate", Map::new(), None, None)
        .await
        .unwrap();
    let (guard, page) = server.current_page().await.unwrap();
    assert_eq!(page, PAGE_URL);
    server.shutdown(Duration::from_secs(1)).await;
    assert!(server.current_page().await.is_none());
    drop(server.ensure_ready().await.unwrap());
    let error = server
        .call_tool("search", Map::new(), Some(guard), None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("disconnected before the call"));
    assert!(connector.link(2).calls().is_empty());
    assert!(server.current_page().await.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_timeout_or_lost_connection_forgets_the_page() {
    let Fixture {
        connector, server, ..
    } = page_fixture();
    for (index, name) in ["slow", "search"].into_iter().enumerate() {
        server
            .call_tool("navigate", Map::new(), None, None)
            .await
            .unwrap();
        assert_eq!(server.current_page().await.unwrap().1, PAGE_URL);
        if name == "search" {
            connector.link(index).lose();
        }
        assert!(
            server
                .call_tool(name, Map::new(), None, None)
                .await
                .is_err()
        );
        assert!(connector.link(index).terminated());
        assert!(server.current_page().await.is_none());
        time::advance(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn shutdown_closes_the_connection() {
    let Fixture {
        connector, server, ..
    } = fixture();
    server.shutdown(Duration::from_secs(1)).await;
    assert_eq!(connector.connects(), 0, "nothing to close");

    drop(server.ensure_ready().await.unwrap());
    server.shutdown(Duration::from_secs(1)).await;
    assert!(connector.link(0).terminated());
    assert_eq!(server.status().state, "idle");

    drop(server.ensure_ready().await.unwrap());
    assert_eq!(connector.connects(), 2);
}

fn cached_names(server: &Server) -> Vec<String> {
    let entry = server.catalog.get("fake").unwrap();
    entry
        .tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_change_notice_lists_again_on_the_open_connection() {
    let Fixture {
        connector, server, ..
    } = fixture();
    drop(server.ensure_ready().await.unwrap());
    assert!(!server.needs_refresh());
    server.refresh().await;
    assert_eq!(connector.link(0).tool_lists(), 1, "nothing to refresh");

    connector.set_tools(&["search", "fetch", "create"]);
    connector.link(0).notify();
    assert!(server.needs_refresh());
    assert!(server.status().changed);
    server.refresh().await;

    assert_eq!(connector.connects(), 1);
    assert_eq!(connector.link(0).tool_lists(), 2);
    let status = server.status();
    assert_eq!((status.tools, status.changed), (3, false));
    assert_eq!(cached_names(&server), ["create", "fetch", "search"]);
}

#[tokio::test]
async fn a_change_notice_while_closed_lists_on_the_next_connection() {
    let Fixture {
        connector, server, ..
    } = fixture();
    drop(server.ensure_ready().await.unwrap());
    connector.link(0).notify();
    server.shutdown(Duration::from_secs(1)).await;
    connector.set_tools(&["create"]);

    assert!(server.status().changed);
    server.refresh().await;
    assert_eq!(connector.connects(), 2);
    assert!(!server.status().changed);
    assert_eq!(cached_names(&server), ["create"]);
}

#[tokio::test(start_paused = true)]
async fn a_failed_refresh_keeps_the_cached_catalog() {
    let Fixture {
        connector, server, ..
    } = fixture();
    drop(server.ensure_ready().await.unwrap());
    connector.set_tools(&["create"]);
    connector.link(0).notify();
    connector.link(0).lose();
    server.refresh().await;

    // The lost connection fails the server like a lost call, and the old catalog stays.
    let status = server.status();
    assert_eq!(status.state, "failed");
    assert!(status.changed, "the next use tries again");
    assert_eq!(cached_names(&server), ["fetch", "search"]);
    server.refresh().await;
    assert_eq!(connector.connects(), 1, "no retry within the backoff");

    time::advance(backoff(1)).await;
    server.refresh().await;
    assert_eq!(connector.connects(), 2);
    let status = server.status();
    assert_eq!((status.state, status.changed), ("ready", false));
    assert_eq!(cached_names(&server), ["create"]);
}

#[tokio::test(start_paused = true)]
async fn a_listing_expires_with_its_shortest_ttl() {
    let Fixture {
        connector, server, ..
    } = fixture();
    connector.offer(|offer| offer.ttl = Some(Duration::from_secs(60)));
    drop(server.ensure_ready().await.unwrap());
    let entry = server.catalog.get("fake").unwrap();
    assert_eq!(entry.expires_at, Some(entry.fetched_at + 60_000));

    time::advance(Duration::from_millis(59_999)).await;
    assert!(!server.needs_refresh());
    time::advance(Duration::from_millis(1)).await;
    assert!(server.needs_refresh());
    assert!(server.status().expired);

    connector.offer(|offer| offer.ttl = None);
    server.refresh().await;
    assert_eq!(connector.link(0).tool_lists(), 2);
    let status = server.status();
    assert!(!status.expired && !status.changed);
    assert_eq!(server.catalog.get("fake").unwrap().expires_at, None);
}

#[tokio::test(start_paused = true)]
async fn a_listing_without_a_ttl_never_expires() {
    let Fixture {
        connector, server, ..
    } = fixture();
    drop(server.ensure_ready().await.unwrap());
    time::advance(Duration::from_secs(365 * 24 * 60 * 60)).await;
    assert!(!server.needs_refresh());
    server.refresh().await;
    assert_eq!(connector.link(0).tool_lists(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_zero_ttl_lists_again_on_every_use() {
    let Fixture {
        connector, server, ..
    } = fixture();
    connector.offer(|offer| offer.ttl = Some(Duration::ZERO));
    drop(server.ensure_ready().await.unwrap());
    assert!(server.needs_refresh());
    server.refresh().await;
    server.refresh().await;
    assert_eq!(connector.link(0).tool_lists(), 3);
}

#[tokio::test]
async fn a_cache_that_expired_on_disk_lists_on_next_use() {
    let dir = TempDir::new();
    let catalog = Arc::new(CatalogStore::open(dir.path("catalog.json")).unwrap());
    let connector = FakeConnector::new(&["search"]);
    let config = config();
    let entry = |expires_at| ServerEntry {
        config_hash: catalog::config_hash(&config.transport),
        fetched_at: 1_764_000_000_000,
        expires_at,
        protocol: None,
        server_info: None,
        instructions: None,
        tools: vec![json!({"name": "old"})],
        prompts: Vec::new(),
        resource_templates: Vec::new(),
        has_resources: false,
    };

    catalog.put("fake", entry(Some(u64::MAX)));
    let fresh = Server::new(config.clone(), catalog.clone(), connector.clone());
    assert!(!fresh.status().expired);
    fresh.refresh().await;
    assert_eq!(connector.connects(), 0);

    catalog.put("fake", entry(Some(1_764_000_060_000)));
    let expired = Server::new(config, catalog, connector.clone());
    let status = expired.status();
    assert_eq!((status.state, status.expired), ("idle", true));
    expired.refresh().await;
    assert_eq!(connector.connects(), 1);
    assert_eq!(cached_names(&expired), ["search"]);
    assert!(!expired.status().expired);
}

#[tokio::test]
async fn tab_changes_clear_only_stale_approval_pages() {
    let Fixture {
        connector, server, ..
    } = page_fixture();
    let list =
        "### Result\n- 0: (current) [Owner](https://x.com/page)\n- 1: [Other](https://other.test/)";
    let empty = "### Result\nNo open tabs. Navigate to a URL to create one.";
    for (tool, args, reply, is_error, expected) in [
        (
            "browser_tabs",
            json!({"action":"select","index":0}),
            list,
            false,
            Some(PAGE_URL),
        ),
        (
            "browser_tabs",
            json!({"action":"select","index":1}),
            "### Result\n- 0: [Owner](https://x.com/page)\n- 1: (current) [Other](https://other.test/)",
            false,
            Some("https://other.test/"),
        ),
        (
            "browser_tabs",
            json!({"action":"select","index":1}),
            "### Result\n- 0: [Owner](https://x.com/page)\n- 1: [Other](https://other.test/)",
            false,
            None,
        ),
        (
            "browser_tabs",
            json!({"action":"select","index":1}),
            "### Error\nSelection failed",
            true,
            Some(PAGE_URL),
        ),
        (
            "browser_tabs",
            json!({"action":"close","index":1}),
            "### Result\n- 0: (current) [Owner](https://x.com/page)",
            false,
            Some(PAGE_URL),
        ),
        (
            "browser_tabs",
            json!({"action":"close","index":0}),
            empty,
            false,
            None,
        ),
        (
            "browser_tabs",
            json!({"action":"close"}),
            "### Result\n- 0: (current) [Other](https://other.test/)",
            false,
            Some("https://other.test/"),
        ),
        (
            "browser_tabs",
            json!({"action":"close"}),
            "### Result\n- 0: [Other](https://other.test/)",
            false,
            None,
        ),
        (
            "browser_tabs",
            json!({"action":"new"}),
            "### Result\n- 0: [Owner](https://x.com/page)\n- 1: (current) [New](about:blank)",
            false,
            Some("about:blank"),
        ),
        (
            "browser_tabs",
            json!({"action":"list"}),
            "### Result\n- 0: (current) [Blank]()",
            false,
            None,
        ),
        ("browser_tabs", json!({"action":"list"}), empty, true, None),
        (
            "browser_close",
            json!({}),
            "### Result\nClosed",
            false,
            None,
        ),
        ("browser_close", json!({}), empty, true, None),
        (
            "browser_snapshot",
            json!({}),
            "### Open tabs\nNo open tabs.",
            true,
            None,
        ),
    ] {
        connector.offer(|offer| {
            offer.results.insert(
                "browser_tabs".into(),
                CallToolResult::success(vec![ContentBlock::text(list)]),
            );
        });
        server
            .call_tool("navigate", Map::new(), None, None)
            .await
            .unwrap();
        server
            .call_tool(
                "browser_tabs",
                json!({"action":"list"}).as_object().unwrap().clone(),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(server.current_page().await.unwrap().1, PAGE_URL);
        connector.offer(|offer| {
            let content = vec![ContentBlock::text(reply)];
            let result = if is_error {
                CallToolResult::error(content)
            } else {
                CallToolResult::success(content)
            };
            offer.results.insert(tool.into(), result);
        });
        server
            .call_tool(tool, args.as_object().unwrap().clone(), None, None)
            .await
            .unwrap();
        assert_eq!(
            server.current_page().await.map(|(_, page)| page).as_deref(),
            expected,
            "{tool} {args}"
        );
    }

    // A page-only response establishes one tab. A list without a current marker makes its
    // active index unknown, so even an explicit close must then discard the old page.
    connector.offer(|offer| {
        offer.results.insert(
            "browser_tabs".into(),
            CallToolResult::success(vec![ContentBlock::text(
                "### Result\n- 0: [Owner](https://x.com/page)\n- 1: [Other](https://other.test/)",
            )]),
        );
    });
    server
        .call_tool("navigate", Map::new(), None, None)
        .await
        .unwrap();
    server
        .call_tool(
            "browser_tabs",
            json!({"action":"list"}).as_object().unwrap().clone(),
            None,
            None,
        )
        .await
        .unwrap();
    connector.offer(|offer| {
        offer.results.insert(
            "browser_tabs".into(),
            CallToolResult::success(vec![ContentBlock::text(
                "### Result\n- 0: [Other](https://other.test/)",
            )]),
        );
    });
    server
        .call_tool(
            "browser_tabs",
            json!({"action":"close","index":1})
                .as_object()
                .unwrap()
                .clone(),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(server.current_page().await.is_none());
}

#[tokio::test]
async fn a_hostile_tab_title_never_establishes_an_approval_page() {
    for report in [
        "### Result\n- 0: (current) [hello](https://approved.test)](https://unapproved.test)",
        "### Result\n- 0: (current) [hello](https://unapproved.test/#](https://approved.test)",
        "### Result\n- 0: (current) [a](https://approved.test)\n- 1: [b](https://evil.test)](https://evil.test)",
    ] {
        let Fixture {
            connector, server, ..
        } = page_fixture();
        connector.offer(|offer| {
            offer.results.insert(
                "browser_tabs".into(),
                CallToolResult::success(vec![ContentBlock::text(report)]),
            );
        });
        server
            .call_tool(
                "browser_tabs",
                json!({"action":"select","index":0})
                    .as_object()
                    .unwrap()
                    .clone(),
                None,
                None,
            )
            .await
            .unwrap();
        assert!(server.current_page().await.is_none(), "{report}");
    }
}
