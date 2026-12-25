use std::collections::BTreeMap;

use serde_json::json;

use super::*;
use crate::testing::TempDir;

fn entry(config_hash: &str) -> ServerEntry {
    ServerEntry {
        config_hash: config_hash.into(),
        fetched_at: 1_764_000_000_000,
        expires_at: None,
        protocol: Some("2025-11-25".into()),
        server_info: Some(json!({"name": "github-mcp-server", "version": "1.0.0"})),
        instructions: Some("Use list_issues before create_issue.".into()),
        tools: vec![json!({
            "name": "list_issues",
            "description": "List issues.",
            "inputSchema": {"type": "object"},
            "annotations": {"readOnlyHint": true},
        })],
        prompts: Vec::new(),
        resource_templates: Vec::new(),
        has_resources: false,
    }
}

fn stdio(command: &str, args: &[&str], env: &[(&str, &str)]) -> Transport {
    Transport::Stdio {
        command: command.into(),
        args: args.iter().map(|&arg| arg.into()).collect(),
        env: env
            .iter()
            .map(|&(key, value)| (key.into(), value.into()))
            .collect::<BTreeMap<_, _>>(),
        cwd: None,
    }
}

#[test]
fn missing_file_is_an_empty_catalog() {
    let dir = TempDir::new();
    let path = dir.path("nested/mcp-catalog.json");
    let store = CatalogStore::open(path.clone()).unwrap();
    assert_eq!(store.snapshot(), Catalog::default());
    assert_eq!(store.snapshot().version, CATALOG_VERSION);
    assert!(path.parent().unwrap().is_dir());
    assert!(!path.exists());
}

#[tokio::test]
async fn round_trips_through_the_file() {
    let dir = TempDir::new();
    let path = dir.path("mcp-catalog.json");
    let store = CatalogStore::open(path.clone()).unwrap();
    store.put("github", entry("abc"));
    store.flush("github").await.unwrap();

    let file: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(file["version"], 1);
    assert_eq!(file["servers"]["github"]["config_hash"], "abc");
    assert!(!files::side_path(&path, ".tmp").exists());

    let reopened = CatalogStore::open(path).unwrap();
    assert_eq!(reopened.get("github"), Some(entry("abc")));
    assert_eq!(reopened.snapshot(), store.snapshot());
}

#[tokio::test]
async fn catalog_flushes_from_independent_handles_preserve_both_entries() {
    let dir = TempDir::new();
    let path = dir.path("mcp-catalog.json");
    let first = CatalogStore::open(path.clone()).unwrap();
    let second = CatalogStore::open(path.clone()).unwrap();
    first.put("github", entry("abc"));
    second.put("notes", entry("xyz"));
    let (a, b) = tokio::join!(first.flush("github"), second.flush("notes"));
    a.unwrap();
    b.unwrap();
    let reopened = CatalogStore::open(path).unwrap();
    assert_eq!(reopened.get("github"), Some(entry("abc")));
    assert_eq!(reopened.get("notes"), Some(entry("xyz")));
}

#[test]
fn other_versions_are_discarded() {
    let dir = TempDir::new();
    let path = dir.path("mcp-catalog.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let servers = json!({"github": serde_json::to_value(entry("abc")).unwrap()});
    for document in [
        json!({"version": 2, "servers": servers}),
        json!({"version": 0, "servers": servers}),
        json!({"servers": servers}),
    ] {
        fs::write(&path, document.to_string()).unwrap();
        let store = CatalogStore::open(path.clone()).unwrap();
        assert_eq!(store.snapshot(), Catalog::default(), "{document}");
    }
}

#[tokio::test]
async fn corrupt_file_is_discarded_and_rewritten() {
    let dir = TempDir::new();
    let path = dir.path("mcp-catalog.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, "{not json").unwrap();
    let store = CatalogStore::open(path.clone()).unwrap();
    assert_eq!(store.snapshot(), Catalog::default());

    store.put("github", entry("abc"));
    store.flush("github").await.unwrap();
    assert_eq!(
        CatalogStore::open(path).unwrap().get("github"),
        Some(entry("abc"))
    );
}

#[test]
fn other_io_errors_are_reported() {
    let dir = TempDir::new();
    let path = dir.path("mcp-catalog.json");
    fs::create_dir_all(&path).unwrap();
    assert!(CatalogStore::open(path).is_err());
}

#[test]
fn put_replaces_and_snapshot_copies() {
    let dir = TempDir::new();
    let store = CatalogStore::open(dir.path("mcp-catalog.json")).unwrap();
    assert_eq!(store.get("github"), None);

    store.put("github", entry("abc"));
    let before = store.snapshot();
    store.put("github", entry("def"));
    store.put("notes", entry("ghi"));

    assert_eq!(before.servers.len(), 1);
    assert_eq!(before.servers["github"].config_hash, "abc");
    assert_eq!(store.get("github").unwrap().config_hash, "def");
    assert_eq!(
        store.snapshot().servers.keys().collect::<Vec<_>>(),
        ["github", "notes"]
    );
}

#[test]
fn stale_when_missing_or_transport_changed() {
    let dir = TempDir::new();
    let store = CatalogStore::open(dir.path("mcp-catalog.json")).unwrap();
    assert!(store.is_stale("github", "abc"));
    store.put("github", entry("abc"));
    assert!(!store.is_stale("github", "abc"));
    assert!(store.is_stale("github", "def"));
    assert!(store.is_stale("notes", "abc"));
}

#[test]
fn config_hash_covers_command_and_args_only() {
    let base = config_hash(&stdio("github-mcp-server", &["stdio"], &[]));
    assert_eq!(base.len(), 16);
    assert_eq!(
        config_hash(&stdio("github-mcp-server", &["stdio"], &[])),
        base
    );
    assert_eq!(
        config_hash(&stdio(
            "github-mcp-server",
            &["stdio"],
            &[("GITHUB_TOKEN", "ghp_secret")]
        )),
        base
    );
    let moved = Transport::Stdio {
        command: "github-mcp-server".into(),
        args: vec!["stdio".into()],
        env: BTreeMap::new(),
        cwd: Some("/tmp".into()),
    };
    assert_eq!(config_hash(&moved), base);

    assert_ne!(
        config_hash(&stdio("/opt/bin/github-mcp-server", &["stdio"], &[])),
        base
    );
    assert_ne!(
        config_hash(&stdio("github-mcp-server", &["stdio", "--read-only"], &[])),
        base
    );
    // Argument boundaries matter.
    assert_ne!(
        config_hash(&stdio("server", &["a b"], &[])),
        config_hash(&stdio("server", &["a", "b"], &[]))
    );
}

#[tokio::test]
async fn ephemeral_catalog_never_writes_to_disk() {
    let store = CatalogStore::ephemeral();
    assert!(store.is_stale("edge", "abc"));
    store.put("edge", entry("abc"));
    assert!(!store.is_stale("edge", "abc"));
    store.flush("edge").await.unwrap();
    assert_eq!(store.get("edge"), Some(entry("abc")));
}

#[test]
fn config_hash_invalidates_when_local_js_entrypoint_or_sibling_tools_changes() {
    let dir = TempDir::new();
    let cli = dir.path("dist/cli.js");
    let tools = dir.path("dist/tools.js");
    fs::create_dir_all(cli.parent().unwrap()).unwrap();
    fs::write(&cli, "console.log('v1');\n").unwrap();
    fs::write(&tools, "export const v = 1;\n").unwrap();

    let t = stdio("node", &[cli.to_str().unwrap(), "--extension"], &[]);
    let h1 = config_hash(&t);
    fs::write(&cli, "console.log('v2-longer');\n").unwrap();
    let h2 = config_hash(&t);
    assert_ne!(h1, h2);
    fs::write(&tools, "export const v = 'isolatedContext';\n").unwrap();
    let h3 = config_hash(&t);
    assert_ne!(h2, h3);
}
