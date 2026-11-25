use std::os::unix::fs::PermissionsExt;

use serde_json::json;

use super::*;
use crate::testing::TempDir;

const URL: &str = "https://mcp.example.com/mcp";

fn tokens(access: &str) -> StoredCredentials {
    serde_json::from_value(json!({
        "client_id": "client-1",
        "token_response": {
            "access_token": access,
            "token_type": "Bearer",
            "expires_in": 3600,
            "refresh_token": "refresh-1",
        },
        "granted_scopes": [],
        "token_received_at": 1,
        "issuer": "https://auth.example.com",
    }))
    .unwrap()
}

fn client(url: &str) -> Entry {
    Entry {
        url: url.to_owned(),
        client_id: "client-1".to_owned(),
        client_secret: Some("client-secret".to_owned()),
        tokens: None,
    }
}

fn access_token(stored: &StoredCredentials) -> String {
    serde_json::to_value(stored).unwrap()["token_response"]["access_token"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn saved_tokens_are_private_and_found_by_server_and_url() {
    let dir = TempDir::new();
    let path = dir.path("data/mcp-credentials.json");
    let credentials = Credentials::new(path.clone());
    assert!(!credentials.has_tokens("linear", URL));

    let store = credentials.store(
        "https://auth.example.com".to_owned(),
        "linear".to_owned(),
        client(URL),
    );
    store.save(tokens("access-1")).await.unwrap();

    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(path.parent().unwrap()), 0o700);
    assert!(credentials.has_tokens("linear", URL));
    assert!(!credentials.has_tokens("linear", "https://other.example.com/mcp"));
    assert!(!credentials.has_tokens("notion", URL));
    let (issuer, entry) = credentials.find("linear", URL).unwrap().unwrap();
    assert_eq!(issuer, "https://auth.example.com");
    assert_eq!(entry.client_id, "client-1");
    assert_eq!(entry.client_secret.as_deref(), Some("client-secret"));
    assert_eq!(
        access_token(&store.load().await.unwrap().unwrap()),
        "access-1"
    );

    let document: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(document["version"], 1);
    assert_eq!(
        document["issuers"]["https://auth.example.com"]["linear"]["url"],
        URL
    );
}

#[tokio::test]
async fn a_new_login_moves_the_server_to_its_issuer() {
    let dir = TempDir::new();
    let credentials = Credentials::new(dir.path("mcp-credentials.json"));
    let old = credentials.store(
        "https://old.example.com".to_owned(),
        "linear".to_owned(),
        client(URL),
    );
    old.save(tokens("old")).await.unwrap();
    let other = credentials.store(
        "https://old.example.com".to_owned(),
        "notion".to_owned(),
        client(URL),
    );
    other.save(tokens("notion")).await.unwrap();

    let new = credentials.store(
        "https://new.example.com".to_owned(),
        "linear".to_owned(),
        client(URL),
    );
    new.save(tokens("new")).await.unwrap();

    let (issuer, _) = credentials.find("linear", URL).unwrap().unwrap();
    assert_eq!(issuer, "https://new.example.com");
    assert!(old.load().await.unwrap().is_none());
    assert_eq!(access_token(&new.load().await.unwrap().unwrap()), "new");
    assert_eq!(
        access_token(&other.load().await.unwrap().unwrap()),
        "notion"
    );
}

#[tokio::test]
async fn clearing_or_rejecting_tokens_keeps_the_client() {
    let dir = TempDir::new();
    let credentials = Credentials::new(dir.path("mcp-credentials.json"));
    let store = credentials.store(
        "https://auth.example.com".to_owned(),
        "linear".to_owned(),
        client(URL),
    );
    store.save(tokens("access-1")).await.unwrap();

    // A rejection of tokens a later login replaced leaves the new ones.
    store
        .on_refresh_token_rejected(&tokens("stale"))
        .await
        .unwrap();
    assert!(credentials.has_tokens("linear", URL));

    store
        .on_refresh_token_rejected(&tokens("access-1"))
        .await
        .unwrap();
    assert!(!credentials.has_tokens("linear", URL));
    let (_, entry) = credentials.find("linear", URL).unwrap().unwrap();
    assert_eq!(entry.client_id, "client-1");

    store.save(tokens("access-2")).await.unwrap();
    store.clear().await.unwrap();
    assert!(store.load().await.unwrap().is_none());
    assert!(credentials.find("linear", URL).unwrap().is_some());
}

#[tokio::test]
async fn tokens_for_another_url_are_ignored() {
    let dir = TempDir::new();
    let credentials = Credentials::new(dir.path("mcp-credentials.json"));
    let old = credentials.store(
        "https://auth.example.com".to_owned(),
        "linear".to_owned(),
        client("https://old.example.com/mcp"),
    );
    old.save(tokens("old")).await.unwrap();

    let moved = credentials.store(
        "https://auth.example.com".to_owned(),
        "linear".to_owned(),
        client(URL),
    );
    assert!(moved.load().await.unwrap().is_none());
    assert!(!credentials.has_tokens("linear", URL));
}

#[tokio::test]
async fn unreadable_or_other_version_files_count_as_empty() {
    let dir = TempDir::new();
    let path = dir.path("mcp-credentials.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let credentials = Credentials::new(path.clone());

    fs::write(&path, br#"{"version": 1, "issuers": {"x": "access-secret"#).unwrap();
    assert!(credentials.find("linear", URL).unwrap().is_none());
    fs::write(&path, br#"{"version": 2, "issuers": {}}"#).unwrap();
    assert!(credentials.find("linear", URL).unwrap().is_none());

    // A save replaces an unreadable file rather than failing.
    let store = credentials.store(
        "https://auth.example.com".to_owned(),
        "linear".to_owned(),
        client(URL),
    );
    store.save(tokens("access-1")).await.unwrap();
    assert!(credentials.has_tokens("linear", URL));
}

#[test]
fn debug_hides_the_client_secret_and_tokens() {
    let entry = Entry {
        tokens: Some(tokens("access-secret")),
        ..client(URL)
    };
    let printed = format!("{entry:?}");
    assert!(!printed.contains("client-secret"), "{printed}");
    assert!(!printed.contains("access-secret"), "{printed}");
    assert!(!printed.contains("refresh-1"), "{printed}");
}
