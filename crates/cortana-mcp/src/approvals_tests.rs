use serde_json::Value;

use super::*;
use crate::testing::TempDir;

fn open(dir: &TempDir) -> Approvals {
    Approvals::open(dir.path("data/mcp-approvals.json")).unwrap()
}

/// Writes `contents` as the approvals file, creating its directory.
fn write_file(dir: &TempDir, contents: &str) {
    let path = dir.path("data/mcp-approvals.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[tokio::test]
async fn insert_then_get() {
    let dir = TempDir::new();
    let approvals = open(&dir);
    assert_eq!(approvals.get("github__create_issue"), None);
    assert!(approvals.keys().is_empty());

    approvals
        .insert("github__create_issue".into(), "aaaa".into())
        .await
        .unwrap();
    assert_eq!(
        approvals.get("github__create_issue").as_deref(),
        Some("aaaa")
    );

    approvals
        .insert("github__create_issue".into(), "bbbb".into())
        .await
        .unwrap();
    assert_eq!(
        approvals.get("github__create_issue").as_deref(),
        Some("bbbb")
    );
    assert_eq!(approvals.keys(), ["github__create_issue"]);
}

#[tokio::test]
async fn revoke_one_key() {
    let dir = TempDir::new();
    let approvals = open(&dir);
    approvals
        .insert("github__create_issue".into(), "a".into())
        .await
        .unwrap();
    approvals
        .insert("notes@notes://weekly/{week}".into(), "b".into())
        .await
        .unwrap();

    let removed = approvals
        .revoke(Some("github__create_issue"))
        .await
        .unwrap();
    assert_eq!(removed, ["github__create_issue"]);
    assert_eq!(approvals.get("github__create_issue"), None);
    assert_eq!(approvals.keys(), ["notes@notes://weekly/{week}"]);
    assert_eq!(open(&dir).keys(), ["notes@notes://weekly/{week}"]);
}

#[tokio::test]
async fn revoke_all_returns_sorted_keys() {
    let dir = TempDir::new();
    let approvals = open(&dir);
    for key in ["notes@notes://a", "github__z", "github__a"] {
        approvals.insert(key.into(), "h".into()).await.unwrap();
    }

    let removed = approvals.revoke(None).await.unwrap();
    assert_eq!(removed, ["github__a", "github__z", "notes@notes://a"]);
    assert!(approvals.keys().is_empty());
    assert!(open(&dir).keys().is_empty());
}

#[tokio::test]
async fn revoke_unknown_removes_nothing() {
    let dir = TempDir::new();
    let path = dir.path("data/mcp-approvals.json");
    let approvals = open(&dir);
    assert!(
        approvals
            .revoke(Some("github__x"))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(approvals.revoke(None).await.unwrap().is_empty());
    assert!(!path.exists());

    approvals
        .insert("github__a".into(), "h".into())
        .await
        .unwrap();
    assert!(
        approvals
            .revoke(Some("github__x"))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(approvals.keys(), ["github__a"]);
}

#[tokio::test]
async fn persists_across_reopen() {
    let dir = TempDir::new();
    let path = dir.path("data/mcp-approvals.json");
    open(&dir)
        .insert("github__create_issue".into(), "aaaa".into())
        .await
        .unwrap();

    let file: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(file["version"], 1);
    assert_eq!(file["tools"]["github__create_issue"]["hash"], "aaaa");
    assert!(
        file["tools"]["github__create_issue"]["at"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(!files::side_path(&path, ".tmp").exists());

    let reopened = open(&dir);
    assert_eq!(
        reopened.get("github__create_issue").as_deref(),
        Some("aaaa")
    );
}

#[tokio::test]
async fn edits_reread_the_file_first() {
    let dir = TempDir::new();
    let first = open(&dir);
    let second = open(&dir);
    first.insert("github__a".into(), "h".into()).await.unwrap();
    second.insert("github__b".into(), "h".into()).await.unwrap();
    assert_eq!(second.keys(), ["github__a", "github__b"]);

    // `first` still has its own view until its next edit.
    assert_eq!(first.keys(), ["github__a"]);
    first.revoke(Some("github__b")).await.unwrap();
    assert_eq!(first.keys(), ["github__a"]);
    assert_eq!(open(&dir).keys(), ["github__a"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_handles_keep_every_insert() {
    let dir = TempDir::new();
    let first = open(&dir);
    let second = open(&dir);
    for round in 0..20 {
        let (a, b) = tokio::join!(
            first.insert(format!("first__{round:02}"), "h".into()),
            second.insert(format!("second__{round:02}"), "h".into()),
        );
        a.unwrap();
        b.unwrap();
    }

    let keys = open(&dir).keys();
    assert_eq!(keys.len(), 40);
    for round in 0..20 {
        assert!(keys.contains(&format!("first__{round:02}")));
        assert!(keys.contains(&format!("second__{round:02}")));
    }
}

#[tokio::test]
async fn corrupt_file_opens_empty() {
    let dir = TempDir::new();
    write_file(&dir, "{not json");
    let approvals = open(&dir);
    assert!(approvals.keys().is_empty());

    // The next edit replaces the unreadable file.
    approvals
        .insert("github__a".into(), "h".into())
        .await
        .unwrap();
    assert_eq!(open(&dir).keys(), ["github__a"]);
}

#[test]
fn other_version_opens_empty() {
    let dir = TempDir::new();
    write_file(
        &dir,
        r#"{"version":2,"tools":{"github__a":{"hash":"h","at":1}}}"#,
    );
    let approvals = open(&dir);
    assert_eq!(approvals.get("github__a"), None);
    assert!(approvals.keys().is_empty());
}

#[test]
fn other_io_errors_are_reported() {
    let dir = TempDir::new();
    let path = dir.path("mcp-approvals.json");
    fs::create_dir_all(&path).unwrap();
    assert!(Approvals::open(path).is_err());
}
