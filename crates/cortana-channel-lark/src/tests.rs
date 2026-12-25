#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[path = "../tests/fixtures/installer.rs"]
mod fixture;
use std::{
    fs,
    future::Future,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    task::JoinHandle,
    time,
};

use super::*;

struct Fake(PathBuf);

impl Fake {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cortana-lark-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        fixture::install(&dir);
        Self(dir)
    }

    fn config(&self) -> LarkConfig {
        LarkConfig {
            command: fixture::command(&self.0),
            data_dir: self.0.join("lark"),
            timezone_offset_secs: 8 * 3600,
            ..LarkConfig::default()
        }
    }

    fn set(&self, name: &str, json: Value) {
        fs::write(self.0.join(format!("{name}.json")), json.to_string()).unwrap();
    }

    fn output(&self, name: &str, data: Value) {
        self.set(name, json!({"ok":true, "data":data}));
    }

    fn error(&self, name: &str, exit: usize, error: Value) {
        fs::write(self.0.join(format!("{name}.exit")), exit.to_string()).unwrap();
        fs::write(
            self.0.join(format!("{name}.stderr")),
            format!("fixture diagnostic\n{}", json!({"ok": false,"error":error})),
        )
        .unwrap();
    }

    fn calls(&self) -> Vec<String> {
        lines(self.0.join("calls"))
    }

    fn call_count(&self, command: &str) -> usize {
        self.calls().iter().filter(|call| *call == command).count()
    }

    fn args(&self, name: &str) -> Vec<String> {
        lines(self.0.join(format!("{name}.args")))
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn lines(path: PathBuf) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn chat(id: &str, mode: &str) -> Chat {
    Chat {
        chat_id: id.into(),
        name: format!("项目 {id}"),
        mode: mode.into(),
    }
}

fn message(chat: &Chat, id: &str, sender: &str, timestamp: i64, body: &str) -> Message {
    Message {
        id: 0,
        message_id: id.into(),
        chat_id: chat.chat_id.clone(),
        chat_name: chat.name.clone(),
        chat_mode: chat.mode.clone(),
        sender_id: sender.into(),
        sender_name: format!("用户 {sender}"),
        sender_type: "user".into(),
        msg_type: "text".into(),
        content: body.into(),
        raw_json: "{}".into(),
        create_time: timestamp.to_string(),
        create_ts: timestamp,
        reply_to_id: None,
        thread_id: None,
        app_link: String::new(),
        is_me: sender == "ou_owner",
        is_bot: false,
        at_me: false,
        inserted_at: 0,
    }
}

#[tokio::test]
async fn archive_checkpoint_flushes_and_truncates_the_wal_while_open() {
    let fake = Fake::new();
    let dir = fake.config().data_dir;
    let archive = LarkArchive::open(&dir).await.unwrap();
    let chat = chat("oc_chat", "p2p");
    let item = message(&chat, "om_checkpoint", "ou_peer", 1, "committed");
    archive.ingest(chat, vec![item], Some(1)).await.unwrap();
    let wal = dir.join("archive.db-wal");
    assert!(fs::metadata(&wal).unwrap().len() > 0);

    archive.checkpoint().await.unwrap();
    assert_eq!(fs::metadata(wal).unwrap().len(), 0);
    let copy = fake.0.join("copy");
    fs::create_dir(&copy).unwrap();
    fs::copy(dir.join("archive.db"), copy.join("archive.db")).unwrap();
    let copied = LarkArchive::open(copy).await.unwrap();
    let context = copied
        .show_context("om_checkpoint", 0, 0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(context.message.content, "committed");
}

fn raw(id: &str, sender: &str, content: &str) -> Value {
    json!({"message_id":id,"sender":{"id":sender,"sender_type":"user","name":sender},
        "create_time":"2026-12-10 17:10","msg_type":"text","content":content})
}

fn raw_at(id: &str, content: &str, timestamp: i64) -> Value {
    let mut item = raw(id, "ou_peer", content);
    item["create_time"] = json!(timestamp);
    item
}

async fn seed(client: &LarkClient, chat: &Chat, id: &str) -> ActionableMessage {
    let ts = cli::parse_timestamp(&json!("2026-12-10 17:10"), 8 * 3600).unwrap();
    let mut messages = client
        .archive()
        .ingest(
            chat.clone(),
            vec![message(chat, id, "ou_peer", ts, "question")],
            Some(ts),
        )
        .await
        .unwrap();
    ActionableMessage {
        message: messages.remove(0),
        context: Vec::new(),
    }
}

#[test]
fn automatic_reply_policy_matches_ids_and_nonempty_display_names() {
    let mut message = message(&chat("oc", "p2p"), "om", "ou_peer", 12345, "question");
    let mut config = LarkConfig::default();
    assert!(config.allows_auto_reply(&message));
    for chat in [&message.chat_id, &message.chat_name] {
        config.never_auto_reply_chats = [chat.clone()].into();
        assert!(!config.allows_auto_reply(&message), "{chat}");
    }
    config.never_auto_reply_chats.clear();
    for sender in [&message.sender_id, &message.sender_name] {
        config.never_auto_reply_senders = [sender.clone()].into();
        assert!(!config.allows_auto_reply(&message), "{sender}");
    }
    config.never_auto_reply_chats = [String::new()].into();
    config.never_auto_reply_senders = [String::new()].into();
    message.chat_name.clear();
    message.sender_name.clear();
    assert!(config.allows_auto_reply(&message));
}

#[test]
fn timestamps_handle_rfc3339_naive_minute_second_and_epoch_with_explicit_offset() {
    let parse = cli::parse_timestamp;
    for input in [
        json!("2026-12-10 17:10"),
        json!("2026-12-10 17:10:00"),
        json!("2026-12-10T17:10"),
        json!("2026-12-10T17:10:00+08:00"),
    ] {
        assert_eq!(
            parse(&input, 28_800),
            parse(&json!("2026-12-10T09:10:00Z"), 0),
            "{input}"
        );
    }
    assert_eq!(
        parse(&json!("2026-12-10T17:10:00.500+0800"), 0),
        Some(1_796_893_800)
    );
    for value in [
        json!(1_700_000_000),
        json!(1_700_000_000_999_i64),
        json!("1700000000999"),
    ] {
        assert_eq!(parse(&value, -3600), Some(1_700_000_000));
    }
    assert_eq!(parse(&json!("1970-01-01 00:00"), -3600), Some(3600));
    for value in [
        Value::Null,
        json!("2026-02-30 00:00"),
        json!("２０２６年"),
        json!(""),
    ] {
        assert_eq!(parse(&value, 0), None);
    }
}

#[tokio::test]
async fn user_cli_commands_filter_discovery_flatten_threads_and_bound_reply_key() {
    let fake = Fake::new();
    fake.set("whoami", json!({"identity":"bot","available":false}));
    fake.output(
        "chats",
        json!({"chats":[
            {"chat_id":"oc_group","name":"项目群","chat_mode":"group"},
            {"chat_id":"oc_ignored","chat_status":"normal"},
            {"chat_id":"oc_dead","chat_status":"dissolved"},
            {"chat_id":"oc_p2p","chat_status":null,"p2p_target_id":"ou_peer"},
            {"chat_id":"oc_capped","chat_status":""},
        ]}),
    );
    let mut first = raw("om_parent", "ou_peer", "Question");
    first["thread_id"] = json!("omt_thread");
    let mut mention = raw("om_thread", "ou_peer", "@主人 资料在哪");
    mention["mentions"] = json!([{"id":"ou_owner","key":"@_user_1"}]);
    first["thread_replies"] = json!([mention]);
    let mut all = raw("om_all", "ou_peer", "大家好");
    all["mentions"] = json!([{"id":"@_all","key":"@_all"},{"id":"ou_owner","key":"@_all"}]);
    fake.output(
        "messages-oc_group",
        json!({"has_more":true,"messages":[
            first, all, raw("om_auto","ou_owner","  [Cortana 代答] 已上线"),
            raw("om_owner","ou_owner","版本正常"),
        ]}),
    );
    let cli = LarkCli::new(LarkConfig {
        max_chats: 2,
        ignore_chat_ids: ["oc_ignored".into()].into(),
        ..fake.config()
    });
    let owner = cli.whoami().await.unwrap();
    assert_eq!(
        owner,
        Identity {
            open_id: "ou_owner".into(),
            name: "登录用户".into()
        }
    );
    assert_eq!(fake.args("whoami"), ["whoami", "--as", "user"]);
    assert_eq!(fake.args("auth"), ["auth", "status", "--json"]);
    let chats = cli.list_chats().await.unwrap();
    assert_eq!(
        chats
            .iter()
            .map(|chat| chat.chat_id.as_str())
            .collect::<Vec<_>>(),
        ["oc_group", "oc_p2p"]
    );
    assert_eq!(chats[1].mode, "p2p");
    assert_eq!(
        fake.args("chats"),
        [
            "im",
            "+chat-list",
            "--as",
            "user",
            "--types",
            "p2p,group",
            "--sort",
            "active_time",
            "--page-size",
            "100",
            "--page-all",
            "--page-limit",
            "5",
            "--format",
            "json"
        ]
    );
    let page = cli.list_messages(&chats[0], 0, 4, &owner).await.unwrap();
    assert!(page.has_more);
    assert_eq!(
        fake.args("messages-oc_group"),
        [
            "im",
            "+chat-messages-list",
            "--as",
            "user",
            "--chat-id",
            "oc_group",
            "--start",
            "1970-01-01T08:00:00+08:00",
            "--order",
            "asc",
            "--page-size",
            "50",
            "--page-all",
            "--page-limit",
            "4",
            "--no-reactions",
            "--format",
            "json"
        ]
    );
    let [parent, thread, all, bot, owner_message] = page.messages.as_slice() else {
        panic!("{page:?}")
    };
    assert!(!parent.is_actionable());
    assert!(thread.is_actionable());
    assert_eq!(thread.thread_id.as_deref(), Some("omt_thread"));
    assert!(!all.at_me && !all.is_actionable());
    assert!(bot.is_me && bot.is_bot);
    assert!(owner_message.is_me && !owner_message.is_bot);
    assert_eq!(thread.create_ts, parent.create_ts);
    let key = "字".repeat(51);
    assert_eq!(
        cli.reply_message("om_thread", "@测试 & <内容>", &key)
            .await
            .unwrap(),
        "om_sent"
    );
    assert_eq!(
        fake.args("reply"),
        [
            "im",
            "+messages-reply",
            "--as",
            "user",
            "--message-id",
            "om_thread",
            "--msg-type",
            "text",
            "--content",
            r#"{"text":"@测试 & <内容>"}"#,
            "--idempotency-key",
            &"字".repeat(50),
            "--format",
            "json"
        ]
    );
}

#[tokio::test]
async fn errors_classify_binary_auth_rate_limits_network_and_timeout() {
    let fake = Fake::new();
    let cli = LarkCli::new(fake.config());
    let missing = LarkCli::new(LarkConfig {
        command: fake.0.join("missing"),
        ..fake.config()
    });
    assert_eq!(missing.whoami().await.unwrap_err(), CliError::CliMissing);
    fake.set(
        "whoami",
        json!({
            "available": false,
            "identity": "user",
            "tokenStatus": "missing",
            "onBehalfOf": {"openId": "ou_owner", "userName": "Owner"},
            "hint": "run: lark-cli auth login --help"
        }),
    );
    fake.set(
        "auth",
        json!({
            "identity": "bot",
            "identities": {
                "bot": {"status": "ready", "available": true},
                "user": {
                    "status": "missing",
                    "available": false,
                    "message": "User identity: missing (no token in keychain)",
                    "openId": "ou_owner",
                    "userName": "Owner"
                }
            }
        }),
    );
    assert_eq!(
        cli.whoami().await.unwrap_err(),
        CliError::Unauthorized("User identity: missing (no token in keychain)".into())
    );
    fs::remove_file(fake.0.join("whoami.json")).unwrap();
    fs::remove_file(fake.0.join("auth.json")).unwrap();
    fake.error("chats", 3, json!({"type":"authorization","missing_scopes":["im:message:readonly"],"message":"scope missing"}));
    assert_eq!(
        cli.list_chats().await.unwrap_err(),
        CliError::Unauthorized("scope missing".into())
    );
    fake.error("chats", 4, json!({}));
    assert!(matches!(
        cli.list_chats().await,
        Err(CliError::Unauthorized(_))
    ));
    fake.error("chats", 4, json!({"type":"network","message":"temporary"}));
    assert_eq!(
        cli.list_chats().await.unwrap_err(),
        CliError::transient("temporary")
    );
    fake.error(
        "chats",
        7,
        json!({"subtype":"rate_limit","retry_after":8,"message":"slow down"}),
    );
    assert_eq!(
        cli.list_chats().await.unwrap_err(),
        CliError::Transient {
            message: "slow down".into(),
            retry_after: Some(Duration::from_secs(8))
        }
    );
    fs::remove_file(fake.0.join("chats.exit")).unwrap();
    fake.set(
        "chats",
        json!({"ok":false,"error":{"code":99991400,"message":"rate","retry_after":"3"}}),
    );
    assert!(
        matches!(cli.list_chats().await, Err(CliError::Transient { retry_after: Some(after), .. }) if after.as_secs() == 3)
    );
    fs::write(fake.0.join("chats.delay"), "15").unwrap();
    let fast = LarkCli::new(LarkConfig {
        cli_timeout_secs: 1,
        ..fake.config()
    });
    assert_eq!(
        fast.list_chats().await.unwrap_err(),
        CliError::transient("lark-cli 调用超时。")
    );
    assert!(fake.0.join("chats.pid").is_file());
}

#[tokio::test]
async fn archive_orders_minutes_and_late_messages_and_searches_fts_and_cjk() {
    let fake = Fake::new();
    let archive = LarkArchive::open(&fake.config().data_dir).await.unwrap();
    let c = chat("oc_p2p", "p2p");
    let timestamp = 6000;
    let first = message(
        &c,
        "om_first",
        "ou_peer",
        timestamp,
        "Release 版本已上线 alpha",
    );
    let latest = message(&c, "om_latest", "ou_peer", timestamp, "Release 已完成 beta");
    let inserted = archive
        .ingest(c.clone(), vec![first.clone(), latest], Some(timestamp))
        .await
        .unwrap();
    assert!(inserted[0].id < inserted[1].id);
    assert!(
        archive
            .ingest(c.clone(), vec![first], Some(timestamp - 60))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        archive.watermark(&c.chat_id).await.unwrap(),
        Some(timestamp)
    );
    assert!(
        archive
            .peer_spoke_after(&c.chat_id, "om_first")
            .await
            .unwrap()
    );
    let latest = archive
        .latest_actionable(&c.chat_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest.message.message_id, "om_latest");
    assert_eq!(latest.context[0].message_id, "om_first");
    assert_eq!(
        archive
            .action("om_first")
            .await
            .unwrap()
            .unwrap()
            .assessment
            .reason,
        "grouped"
    );

    let found = archive
        .search_messages(
            Search {
                query: "Release ALPHA".into(),
                sender: Some("ou_peer".into()),
                chat_id: Some(c.chat_id.clone()),
                chat_name: Some("项目".into()),
            },
            10,
        )
        .await
        .unwrap();
    assert_eq!(found[0].message_id, "om_first");
    assert_eq!(
        archive
            .search_messages(
                Search {
                    query: "已上 版本".into(),
                    ..Search::default()
                },
                1
            )
            .await
            .unwrap()[0]
            .message_id,
        "om_first"
    );
    assert!(
        archive
            .search_messages(
                Search {
                    query: "版本%".into(),
                    ..Search::default()
                },
                10
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        archive
            .search_messages(
                Search {
                    query: "alpha OR beta".into(),
                    ..Search::default()
                },
                10
            )
            .await
            .unwrap()
            .is_empty()
    );

    archive
        .mark_silent("om_latest", Assessment::default())
        .await
        .unwrap();
    archive
        .ingest(
            c.clone(),
            vec![message(
                &c,
                "om_late_old",
                "ou_owner",
                timestamp - 60,
                "older",
            )],
            None,
        )
        .await
        .unwrap();
    let bot = Message {
        is_bot: true,
        ..message(&c, "om_prefixed", "ou_owner", timestamp, "prefix")
    };
    archive.ingest(c.clone(), vec![bot], None).await.unwrap();
    archive
        .ingest(
            c.clone(),
            vec![message(&c, "om_owner", "ou_owner", timestamp, "owner")],
            None,
        )
        .await
        .unwrap();
    let view = archive
        .show_context("om_latest", 1, 2)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(view.before[0].message_id, "om_first");
    assert_eq!(view.after[1].message_id, "om_owner");
    let action = view.action.unwrap();
    assert_eq!(action.status, ActionStatus::Silent);
    assert_eq!(
        archive
            .list_pending(20)
            .await
            .unwrap()
            .into_iter()
            .map(|(message, _)| message.message_id)
            .collect::<Vec<_>>(),
        ["om_latest"]
    );
    assert!(
        archive
            .mark_done("om_latest", "manual resolution")
            .await
            .unwrap()
    );
    assert!(archive.list_pending(20).await.unwrap().is_empty());
    assert!(!archive.mark_done("om_latest", "second mark").await.unwrap());
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(fake.config().data_dir.join("archive.db"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[tokio::test]
async fn downloads_resources_safely_and_only_reads_supported_lark_links() {
    let fake = Fake::new();
    let config = fake.config();
    let _archive = LarkArchive::open(&config.data_dir).await.unwrap();
    let cli = LarkCli::new(config.clone());
    let sources = resources::resources(
        "![Image](img_png) <file key=\"file_doc\" name=\"../../report.PDF\"/> <audio key=\"file_audio\"/> <video key=\"file_video\"/> ![Image](img_png)",
        "post",
    );
    assert_eq!(
        sources.iter().map(|source| source.key).collect::<Vec<_>>(),
        ["img_png", "file_doc", "file_audio", "file_video"]
    );
    assert!(resources::resources("[Sticker] ![Image](img_sticker)", "text").is_empty());
    assert!(resources::resources("![Image](img_x/../../root)", "text").is_empty());
    for (name, bytes, ext) in [
        ("img_png", &b"\x89PNG\r\n\x1a\n"[..], "png"),
        ("img_jpg", &b"\xff\xd8\xff"[..], "jpg"),
        ("img_gif", &b"GIF89a"[..], "gif"),
        ("img_webp", &b"RIFF----WEBP"[..], "webp"),
        ("img_pdf", &b"%PDF"[..], "pdf"),
    ] {
        fs::write(fake.0.join(format!("download-{name}.bytes")), bytes).unwrap();
        let result = cli
            .download_resource("../om_resource", name, "image", "")
            .await
            .unwrap();
        assert_eq!(
            result.path.parent(),
            Some(config.data_dir.join("attachments").as_path())
        );
        assert_eq!(result.path.extension().unwrap(), ext);
        assert_eq!(fs::read(&result.path).unwrap(), bytes);
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(&result.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let args = fake.args(&format!("download-{name}"));
        assert_eq!(
            &args[..10],
            [
                "im",
                "+messages-resources-download",
                "--as",
                "user",
                "--message-id",
                "../om_resource",
                "--file-key",
                name,
                "--type",
                "image"
            ]
        );
        assert_eq!(args[10], "--output");
        assert!(!args[11].starts_with('/') && !args[11].contains(".."));
        assert_eq!(&args[12..], ["--format", "json"]);
    }
    let file = cli
        .download_resource("om_resource", "file_doc", "file", "../../report.PDF")
        .await
        .unwrap();
    assert_eq!(file.path.extension().unwrap(), "PDF");
    let short_limit = LarkCli::new(LarkConfig {
        max_attachment_bytes: 2,
        ..config.clone()
    });
    let files_before = fs::read_dir(config.data_dir.join("attachments"))
        .unwrap()
        .count();
    assert!(
        short_limit
            .download_resource("om_resource", "img_large", "image", "")
            .await
            .is_err()
    );
    assert_eq!(
        fs::read_dir(config.data_dir.join("attachments"))
            .unwrap()
            .count(),
        files_before
    );
    let links = document_links(
        " [a](https://corp.feishu.cn/docx/abc?key=xyz)，https://corp.feishu.cn/wiki/def https://corp.feishu.cn/minutes/ghi https://corp.feishu.cn.evil.test/docx/no",
    );
    assert_eq!(
        links
            .iter()
            .map(|doc| doc.is_fetchable())
            .collect::<Vec<_>>(),
        [true, true, false]
    );
    for url in [
        "https://example.com/docx/work",
        "https://corp.feishu.cn@other.test/docx/work",
        "https://corp.feishu.cn/sheets/work",
        "https://corp.feishu.cn/base/work",
        "https://corp.feishu.cn/file/work",
        "https://corp.feishu.cn/minutes/work",
    ] {
        assert!(cli.fetch_doc(url).await.is_err(), "{url}");
    }
    assert!(!fake.calls().contains(&"doc".to_owned()));
    let doc = cli.fetch_doc(&links[0].url).await.unwrap();
    assert_eq!(doc.title, "项目说明");
    assert_eq!(
        fake.args("doc"),
        [
            "docs",
            "+fetch",
            "--as",
            "user",
            "--doc",
            &doc.url,
            "--doc-format",
            "markdown",
            "--detail",
            "simple",
            "--format",
            "json"
        ]
    );
}

#[tokio::test]
async fn snapshots_and_doc_ttl_preserve_new_arrivals_during_consolidation() {
    let fake = Fake::new();
    let client = LarkClient::open(fake.config()).await.unwrap();
    let archive = client.archive();
    assert!(!archive.has_undreamed().await.unwrap());
    let c = chat("oc", "p2p");
    seed(&client, &c, "one").await;
    seed(&client, &c, "two").await;
    let url = "https://corp.larksuite.com/docx/abc";
    let doc = client.fetch_or_cached_doc(url).await.unwrap();
    assert_eq!(client.fetch_or_cached_doc(url).await.unwrap(), doc);
    assert_eq!(fake.calls().iter().filter(|&c| c == "doc").count(), 1);
    let snapshot = archive.undreamed_snapshot(1).await.unwrap();
    assert_eq!(snapshot.messages[0].message_id, "one");
    assert_eq!(snapshot.actions[0].status, ActionStatus::Pending);
    assert_eq!(snapshot.docs.len(), 1);

    let fresh = LarkClient::open(LarkConfig {
        doc_cache_ttl_secs: 0,
        ..fake.config()
    })
    .await
    .unwrap();
    fresh.fetch_or_cached_doc(url).await.unwrap();
    seed(&client, &c, "three").await;
    archive.commit_snapshot(snapshot).unwrap();
    let tail = archive.undreamed_snapshot(20).await.unwrap();
    assert_eq!(
        tail.messages
            .iter()
            .map(|m| m.message_id.as_str())
            .collect::<Vec<_>>(),
        ["two", "three"]
    );
    assert_eq!(
        tail.docs.len(),
        1,
        "the same URL was fetched again after snapshot"
    );
    let max = tail.max_id;
    archive.commit_snapshot(tail).unwrap();
    archive.commit_dreamed_through(max - 1).await.unwrap();
    assert!(!archive.has_undreamed().await.unwrap());
}

fn doc_poll_fixture(messages: &[Value]) -> Fake {
    let fake = Fake::new();
    fake.output(
        "chats",
        json!({"chats":[{"chat_id":"oc","chat_mode":"p2p"}]}),
    );
    fake.output("messages-oc", json!({"messages":messages}));
    fake
}

async fn poll_doc_chat(client: &LarkClient, owner: &Identity) {
    let (ready, error) = client.poll_tick(false, owner).await.unwrap();
    assert_eq!(ready, ["oc"]);
    assert!(error.is_none(), "{error:?}");
}

#[tokio::test]
async fn poll_prefetches_supported_documents_with_auto_reply_disabled() {
    let docx = "https://corp.feishu.cn/docx/project?source=chat#intro";
    let wiki = "https://corp.feishu.cn/wiki/handbook";
    let docs = "https://corp.feishu.cn/docs/archive";
    let sheets = "https://corp.feishu.cn/sheets/budget";
    let base = "https://corp.feishu.cn/base/tracker";
    let fake = doc_poll_fixture(&[raw(
        "one",
        "ou_peer",
        &format!("{sheets} {base} [Project]({docx}) {wiki} {docs}"),
    )]);
    let client = LarkClient::open(LarkConfig {
        auto_reply: false,
        ..fake.config()
    })
    .await
    .unwrap();
    let owner = client.identify().await.unwrap();

    poll_doc_chat(&client, &owner).await;

    let archive = client.archive();
    let snapshot = archive.undreamed_snapshot(10).await.unwrap();
    assert_eq!(snapshot.messages[0].message_id, "one");
    assert_eq!(
        snapshot
            .docs
            .iter()
            .map(|doc| doc.url.as_str())
            .collect::<Vec<_>>(),
        [docx, wiki, docs]
    );
    for doc in &snapshot.docs {
        assert!(doc.text.contains("版本 2 已上线。"));
        assert_eq!(
            archive.cached_doc(&doc.url).await.unwrap().as_ref(),
            Some(doc)
        );
    }
    for url in [sheets, base] {
        assert!(archive.cached_doc(url).await.unwrap().is_none());
    }
    assert_eq!(fake.call_count("doc"), 3);
}

#[tokio::test]
async fn poll_skips_document_prefetch_when_disabled() {
    let url = "https://corp.larksuite.com/docx/project";
    let fake = doc_poll_fixture(&[raw("one", "ou_peer", url)]);
    let client = LarkClient::open(LarkConfig {
        fetch_docs: false,
        ..fake.config()
    })
    .await
    .unwrap();
    let owner = client.identify().await.unwrap();

    poll_doc_chat(&client, &owner).await;

    let snapshot = client.archive().undreamed_snapshot(10).await.unwrap();
    assert_eq!(snapshot.messages[0].message_id, "one");
    assert!(snapshot.docs.is_empty());
    assert_eq!(fake.call_count("doc"), 0);
}

#[tokio::test]
async fn overlap_skips_cached_documents_and_new_references_refresh_expired_cache() {
    let url = "https://corp.larksuite.com/docx/project";
    for ttl in [0, 30] {
        let timestamp = now();
        let known = raw_at("known", url, timestamp - 60);
        let fake = doc_poll_fixture(std::slice::from_ref(&known));
        let client = LarkClient::open(LarkConfig {
            doc_cache_ttl_secs: ttl,
            ..fake.config()
        })
        .await
        .unwrap();
        let owner = client.identify().await.unwrap();
        let archive = client.archive();

        poll_doc_chat(&client, &owner).await;
        poll_doc_chat(&client, &owner).await;
        assert_eq!(fake.call_count("doc"), 1, "TTL {ttl}");

        // This expired read predates the known message but still falls within the overlap.
        let mut doc = archive.cached_doc(url).await.unwrap().unwrap();
        doc.fetched_at = timestamp - 90;
        archive.cache_doc(doc).await.unwrap();
        poll_doc_chat(&client, &owner).await;
        assert_eq!(fake.call_count("doc"), 1, "TTL {ttl}");

        // An older message can be inserted after a newer reference to the same URL.
        fake.output(
            "messages-oc",
            json!({"messages":[known, raw_at("late", url, timestamp - 61)]}),
        );
        fake.output("doc", json!({"document":{"content":"# Updated"}}));
        poll_doc_chat(&client, &owner).await;
        assert_eq!(
            archive.cached_doc(url).await.unwrap().unwrap().title,
            "Updated"
        );
        poll_doc_chat(&client, &owner).await;
        assert_eq!(fake.call_count("doc"), 2, "TTL {ttl}");
    }
}

#[tokio::test]
async fn document_prefetch_caps_newest_first_and_fills_the_cache_on_overlap() {
    let oldest = "https://corp.larksuite.com/docx/oldest";
    let older = "https://corp.larksuite.com/wiki/older";
    let middle = "https://corp.larksuite.com/docs/middle";
    let newest_first = "https://corp.larksuite.com/docx/newest-first";
    let newest_second = "https://corp.larksuite.com/docx/newest-second";
    let timestamp = now();
    let fake = doc_poll_fixture(&[
        raw_at("oldest", oldest, timestamp - 60),
        raw_at("older", older, timestamp - 45),
        raw_at(
            "newest",
            &format!("{newest_first} {newest_second}"),
            timestamp,
        ),
        raw_at(
            "middle",
            &format!("{newest_first} {middle}"),
            timestamp - 30,
        ),
    ]);
    let client = LarkClient::open(fake.config()).await.unwrap();
    let owner = client.identify().await.unwrap();
    let archive = client.archive();

    poll_doc_chat(&client, &owner).await;
    let snapshot = archive.undreamed_snapshot(10).await.unwrap();
    assert_eq!(
        snapshot
            .docs
            .iter()
            .map(|doc| doc.url.as_str())
            .collect::<Vec<_>>(),
        [newest_first, newest_second, middle]
    );
    assert_eq!(fake.call_count("doc"), 3);
    archive.commit_snapshot(snapshot).unwrap();

    poll_doc_chat(&client, &owner).await;
    let snapshot = archive.undreamed_snapshot(10).await.unwrap();
    assert!(snapshot.messages.is_empty());
    assert_eq!(
        snapshot
            .docs
            .iter()
            .map(|doc| doc.url.as_str())
            .collect::<Vec<_>>(),
        [older, oldest]
    );
    assert_eq!(fake.call_count("doc"), 5);
}

#[tokio::test]
async fn document_prefetch_cools_down_permanent_failures_and_allows_explicit_retry() {
    let url = "https://corp.larksuite.com/wiki/project";
    let fake = doc_poll_fixture(&[raw("one", "ou_peer", url)]);
    fake.error(
        "doc",
        2,
        json!({"type":"validation","message":"unsupported node"}),
    );
    let client = LarkClient::open(LarkConfig {
        doc_cache_ttl_secs: 0,
        ..fake.config()
    })
    .await
    .unwrap();
    let owner = client.identify().await.unwrap();

    poll_doc_chat(&client, &owner).await;
    poll_doc_chat(&client, &owner).await;
    assert_eq!(fake.call_count("doc"), 1);
    assert!(client.archive().cached_doc(url).await.unwrap().is_none());

    fs::remove_file(fake.0.join("doc.exit")).unwrap();
    let doc = client.fetch_or_cached_doc(url).await.unwrap();
    assert_eq!(client.archive().cached_doc(url).await.unwrap(), Some(doc));
    assert_eq!(fake.call_count("doc"), 2);

    fake.output(
        "messages-oc",
        json!({"messages":[raw("two", "ou_peer", url)]}),
    );
    poll_doc_chat(&client, &owner).await;
    assert_eq!(
        fake.call_count("doc"),
        3,
        "the explicit read cleared the cooldown"
    );
}

#[tokio::test]
async fn document_prefetch_isolates_access_denial_but_propagates_logout() {
    let url = "https://corp.larksuite.com/docx/restricted";
    let fake = doc_poll_fixture(&[raw("one", "ou_peer", url)]);
    fake.error(
        "doc",
        4,
        json!({"type":"authorization","message":"restricted document"}),
    );
    let client = LarkClient::open(fake.config()).await.unwrap();
    let owner = client.identify().await.unwrap();

    poll_doc_chat(&client, &owner).await;
    poll_doc_chat(&client, &owner).await;
    assert!(client.archive().cached_doc(url).await.unwrap().is_none());
    assert_eq!(fake.call_count("doc"), 1);
    assert_eq!(fake.call_count("whoami"), 2);

    fake.error(
        "whoami",
        3,
        json!({"type":"authentication","message":"login expired"}),
    );
    fake.output(
        "messages-oc",
        json!({"messages":[raw("two", "ou_peer", "https://corp.larksuite.com/docx/another")]}),
    );
    let error = client.poll_tick(false, &owner).await.unwrap_err();
    assert!(
        matches!(&error, PollError::Unauthorized(reason) if reason == "login expired"),
        "{error:?}"
    );
    assert!(error.is_terminal());
}

#[tokio::test]
async fn document_prefetch_retries_transient_refresh_failure_on_overlap() {
    let url = "https://corp.larksuite.com/docs/project";
    let timestamp = now();
    let fake = doc_poll_fixture(&[raw_at("one", url, timestamp - 60)]);
    fake.error("doc", 7, json!({"type":"rate_limit","retry_after":30}));
    let client = LarkClient::open(fake.config()).await.unwrap();
    let owner = client.identify().await.unwrap();
    let archive = client.archive();
    let stale = CachedDoc {
        url: url.into(),
        doc_type: "docs".into(),
        title: "Outdated".into(),
        text: "# Outdated".into(),
        fetched_at: timestamp - 7200,
    };
    archive.cache_doc(stale.clone()).await.unwrap();

    poll_doc_chat(&client, &owner).await;
    assert_eq!(archive.cached_doc(url).await.unwrap(), Some(stale));
    assert_eq!(fake.call_count("doc"), 1);

    fs::remove_file(fake.0.join("doc.exit")).unwrap();
    poll_doc_chat(&client, &owner).await;
    assert_eq!(
        archive.cached_doc(url).await.unwrap().unwrap().title,
        "项目说明"
    );
    assert_eq!(fake.call_count("doc"), 2);
}

#[tokio::test]
async fn pre_send_rechecks_peer_and_allows_owner_followup_for_automatic_and_manual_replies() {
    let fake = Fake::new();
    let client = LarkClient::open(fake.config()).await.unwrap();
    let c = chat("oc", "p2p");
    let item = seed(&client, &c, "om_target").await;
    fake.output(
        "messages-oc",
        json!({"messages":[raw("om_target","ou_peer","question"),raw("om_new","ou_peer","new")]}),
    );
    assert_eq!(
        client.pre_send_check(&item, true).await.unwrap(),
        PreSendDecision::PeerSentNewMessage
    );
    assert_eq!(
        client.pre_send_check(&item, true).await.unwrap(),
        PreSendDecision::PeerSentNewMessage
    );
    assert_eq!(
        fake.calls().iter().filter(|&c| c == "messages-oc").count(),
        1
    );
    let new = client
        .archive()
        .show_context("om_new", 0, 0)
        .await
        .unwrap()
        .unwrap()
        .message;
    let next = ActionableMessage {
        message: new,
        context: Vec::new(),
    };
    // A new client forces a fresh lookup, just as a settings change does.
    let client = LarkClient::open(fake.config()).await.unwrap();
    fake.output(
        "messages-oc",
        json!({"messages":[raw("om_owner","ou_owner","owner replied")]}),
    );
    assert_eq!(
        client.pre_send_check(&next, true).await.unwrap(),
        PreSendDecision::Proceed
    );
    assert_eq!(
        client
            .archive()
            .action("om_new")
            .await
            .unwrap()
            .unwrap()
            .status,
        ActionStatus::Pending
    );
    assert!(matches!(
        client
            .send_auto_reply(&next, "自动回复", Assessment::default())
            .await
            .unwrap(),
        ReplyOutcome::Sent(_)
    ));
    assert_eq!(
        client
            .archive()
            .action("om_new")
            .await
            .unwrap()
            .unwrap()
            .status,
        ActionStatus::Replied
    );

    let manual_message = message(
        &c,
        "om_manual_target",
        "ou_peer",
        next.message.create_ts,
        "manual",
    );
    let manual = client
        .archive()
        .ingest(c.clone(), vec![manual_message], None)
        .await
        .unwrap()
        .pop()
        .map(|message| ActionableMessage {
            message,
            context: Vec::new(),
        })
        .unwrap();
    fake.output(
        "messages-oc",
        json!({"messages":[
            raw("om_owner", "ou_owner", "owner replied"),
            raw("om_owner_manual", "ou_owner", "owner replied again")
        ]}),
    );
    assert_eq!(
        client.pre_send_check(&manual, false).await.unwrap(),
        PreSendDecision::Proceed
    );
    assert!(matches!(
        client.send_manual_reply(&manual, "手动回复").await.unwrap(),
        ReplyOutcome::Sent(_)
    ));
    assert_eq!(
        client
            .archive()
            .action("om_manual_target")
            .await
            .unwrap()
            .unwrap()
            .status,
        ActionStatus::Replied
    );
}

#[tokio::test]
async fn send_uses_exact_prefix_and_idempotency_accounts_for_bot_and_enforces_quota() {
    let fake = Fake::new();
    let client = LarkClient::open(LarkConfig {
        max_auto_replies_per_chat_6h: 1,
        ..fake.config()
    })
    .await
    .unwrap();
    let c = chat("oc", "p2p");
    let target = seed(&client, &c, "om_one").await;
    let result = client
        .send_auto_reply(
            &target,
            "[Cortana 代答] [Cortana 代答] 版本 2",
            Assessment::default(),
        )
        .await
        .unwrap();
    assert_eq!(result, ReplyOutcome::Sent("om_sent".into()));
    let args = fake.args("reply");
    assert_eq!(
        serde_json::from_str::<Value>(&args[9]).unwrap(),
        json!({"text": "[Cortana 代答] 版本 2"})
    );
    assert_eq!(args[11], reply_key("om_one"));
    assert_eq!(args[11].len(), 32);
    assert_eq!(
        client.pre_send_check(&target, false).await.unwrap(),
        PreSendDecision::AlreadyHandled
    );
    client
        .archive()
        .ingest(
            c.clone(),
            vec![message(
                &c,
                "om_sent",
                "ou_owner",
                target.message.create_ts,
                "no prefix",
            )],
            None,
        )
        .await
        .unwrap();
    assert!(
        client
            .archive()
            .show_context("om_sent", 0, 0)
            .await
            .unwrap()
            .unwrap()
            .message
            .is_bot
    );

    let later = seed(&client, &c, "om_two").await;
    assert_eq!(
        client.pre_send_check(&later, true).await.unwrap(),
        PreSendDecision::QuotaExceeded
    );
    fake.output("reply", json!({"message_id":"om_manual"}));
    assert_eq!(
        client.send_manual_reply(&later, "原文发送").await.unwrap(),
        ReplyOutcome::Sent("om_manual".into())
    );
    let manual = client.archive().action("om_two").await.unwrap().unwrap();
    assert_eq!(manual.sent_message_id.as_deref(), Some("om_manual"));
    assert_eq!(manual.reply_text.as_deref(), Some("原文发送"));
    assert_eq!(
        client
            .archive()
            .recent_auto_reply_count("oc", 21600)
            .await
            .unwrap(),
        1
    );
}

#[test]
fn either_replied_status_or_sent_id_is_enough_to_prevent_a_duplicate() {
    let mut action = Action {
        message_id: "om_done".into(),
        chat_id: "oc_test".into(),
        status: ActionStatus::Done,
        assessment: Assessment::default(),
        reply_text: Some("测试草稿".into()),
        sent_message_id: None,
        retry_count: 1,
        last_error: Some("测试错误".into()),
        updated_at: 1,
    };
    assert!(!action.is_replied());
    action.sent_message_id = Some("om_sent".into());
    assert!(action.is_replied());
    action.sent_message_id = None;
    action.status = ActionStatus::Replied;
    assert!(action.is_replied());
}

#[tokio::test]
async fn manual_followup_keeps_done_out_of_automatic_work_even_after_a_transient_failure() {
    async fn assert_no_work(archive: &LarkArchive, chat_id: &str) {
        assert!(archive.list_pending(10).await.unwrap().is_empty());
        assert!(archive.latest_actionable(chat_id).await.unwrap().is_none());
        assert!(archive.retry_chats().await.unwrap().is_empty());
    }

    for initial in [ActionStatus::Pending, ActionStatus::Failed] {
        let fake = Fake::new();
        let client = LarkClient::open(fake.config()).await.unwrap();
        let archive = client.archive();
        let chat = chat("oc_test", "p2p");
        let id = "om_done";
        let item = seed(&client, &chat, id).await;
        if initial == ActionStatus::Failed {
            archive
                .record_failure(
                    id,
                    Assessment::default(),
                    "测试草稿".into(),
                    "首次发送失败".into(),
                    true,
                    true,
                )
                .await
                .unwrap();
            assert_eq!(
                archive.retry_chats().await.unwrap(),
                std::slice::from_ref(&chat)
            );
        }
        let before = archive.action(id).await.unwrap().unwrap();
        assert_eq!(before.status, initial);
        assert!(archive.mark_done(id, "owner_marked_done").await.unwrap());
        let done = archive.action(id).await.unwrap().unwrap();
        assert_eq!(done.status, ActionStatus::Done);
        assert!(!done.is_replied());
        assert_eq!(done.reply_text, before.reply_text);
        assert_eq!(done.last_error, before.last_error);
        if initial == ActionStatus::Failed {
            assert_eq!(done.reply_text.as_deref(), Some("测试草稿"));
            assert_eq!(done.last_error.as_deref(), Some("首次发送失败"));
        }
        assert_no_work(archive, &chat.chat_id).await;

        let blocked = ReplyOutcome::Blocked(PreSendDecision::AlreadyHandled);
        for automatic in [true, false] {
            assert_eq!(
                client.pre_send_check(&item, automatic).await.unwrap(),
                PreSendDecision::AlreadyHandled
            );
        }
        assert_eq!(
            client
                .send_auto_reply(&item, "测试", Assessment::default())
                .await
                .unwrap(),
            blocked
        );
        assert_eq!(
            client.send_manual_reply(&item, "测试").await.unwrap(),
            blocked
        );
        assert_eq!(fake.call_count("reply"), 0);

        fake.error("reply", 7, json!({"type":"rate_limit"}));
        assert!(matches!(
            client.send_manual_followup(&item, "授权补发").await,
            Err(PollError::Transient { .. })
        ));
        assert_eq!(fake.call_count("reply"), 1);
        assert_eq!(fake.args("reply")[11], reply_key(id));
        assert_eq!(archive.action(id).await.unwrap().unwrap(), done);
        assert_no_work(archive, &chat.chat_id).await;

        fs::remove_file(fake.0.join("reply.exit")).unwrap();
        fs::remove_file(fake.0.join("reply.stderr")).unwrap();
        assert_eq!(
            client
                .send_manual_followup(&item, "授权补发")
                .await
                .unwrap(),
            ReplyOutcome::Sent("om_sent".into())
        );
        assert_eq!(fake.args("reply")[11], reply_key(id));
        let sent = archive.action(id).await.unwrap().unwrap();
        assert!(sent.is_replied());
        assert_eq!(sent.status, ActionStatus::Replied);
        assert_eq!(sent.sent_message_id.as_deref(), Some("om_sent"));
        assert_eq!(sent.reply_text.as_deref(), Some("授权补发"));
        assert_eq!(sent.assessment.category, "manual");
        assert_eq!(sent.assessment.reason, "owner_approved");
        assert_eq!(
            archive
                .recent_auto_reply_count(&chat.chat_id, 21600)
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            client
                .send_manual_followup(&item, "再次补发")
                .await
                .unwrap(),
            blocked
        );
        assert!(!archive.mark_done(id, "again").await.unwrap());
        assert_eq!(archive.action(id).await.unwrap().unwrap(), sent);
        assert_eq!(fake.call_count("reply"), 2);
    }
}

#[tokio::test]
async fn manual_followups_sharing_an_archive_send_only_once() {
    let fake = Fake::new();
    let host = LarkClient::open(fake.config()).await.unwrap();
    let terminal = LarkClient::open(fake.config()).await.unwrap();
    let item = seed(&host, &chat("oc_test", "p2p"), "om_done").await;
    assert!(
        host.archive()
            .mark_done("om_done", "owner_marked_done")
            .await
            .unwrap()
    );
    let (first, second) = tokio::join!(
        host.send_manual_followup(&item, "授权补发"),
        terminal.send_manual_followup(&item, "授权补发"),
    );
    let outcomes = [first.unwrap(), second.unwrap()];
    assert!(outcomes.contains(&ReplyOutcome::Sent("om_sent".into())));
    assert!(outcomes.contains(&ReplyOutcome::Blocked(PreSendDecision::AlreadyHandled)));
    assert_eq!(fake.call_count("reply"), 1);
}

#[tokio::test]
async fn manual_followup_still_blocks_a_grouped_message_after_a_peer_update() {
    let fake = Fake::new();
    let client = LarkClient::open(fake.config()).await.unwrap();
    let chat = chat("oc_test", "p2p");
    let item = seed(&client, &chat, "om_first").await;
    seed(&client, &chat, "om_new").await;
    let archive = client.archive();
    let latest = archive
        .latest_actionable(&chat.chat_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(latest.message.message_id, "om_new");
    let grouped = archive.action("om_first").await.unwrap().unwrap();
    assert_eq!(grouped.status, ActionStatus::Done);
    assert_eq!(grouped.assessment.reason, "grouped");
    assert_eq!(
        client
            .send_manual_followup(&item, "授权补发")
            .await
            .unwrap(),
        ReplyOutcome::Blocked(PreSendDecision::PeerSentNewMessage)
    );
    assert_eq!(fake.call_count("reply"), 0);
}

#[tokio::test]
async fn retry_and_adaptive_selection_include_only_hot_new_and_retryable_chats() {
    let fake = Fake::new();
    let client = LarkClient::open(LarkConfig {
        fast_poll_chats: 1,
        download_attachments: false,
        ..fake.config()
    })
    .await
    .unwrap();
    let owner = client.identify().await.unwrap();
    fake.output(
        "chats",
        json!({"chats":[{"chat_id":"hot"},{"chat_id":"cold"}]}),
    );
    let (sweep, error) = client.poll_tick(true, &owner).await.unwrap();
    assert!(error.is_none());
    assert_eq!(
        sweep.into_iter().collect::<HashSet<_>>(),
        ["hot".into(), "cold".into()].into()
    );

    let rejected = seed(&client, &chat("retry", "p2p"), "om_retry").await;
    fake.error("reply", 7, json!({"type":"rate_limit"}));
    for count in 1..=3 {
        assert!(matches!(
            client
                .send_auto_reply(&rejected, "test", Assessment::default())
                .await,
            Err(PollError::Transient { .. })
        ));
        assert_eq!(
            client
                .archive()
                .action("om_retry")
                .await
                .unwrap()
                .unwrap()
                .retry_count,
            count
        );
        let mut chats = vec![json!({"chat_id":"hot"}), json!({"chat_id":"cold"})];
        if count == 1 {
            chats.push(json!({"chat_id":"discovered"}));
        }
        fake.output("chats", json!({"chats":chats}));
        let ready = client
            .poll_tick(false, &owner)
            .await
            .unwrap()
            .0
            .into_iter()
            .collect::<HashSet<_>>();
        let mut expected = HashSet::from(["hot".into()]);
        if count < 3 {
            expected.insert("retry".into());
        }
        if count == 1 {
            expected.insert("discovered".into());
        }
        assert_eq!(ready, expected);
    }
}

struct Capture {
    archived: AtomicUsize,
    targets: mpsc::UnboundedSender<ActionableMessage>,
}

#[async_trait]
impl Handler for Capture {
    fn on_messages_archived(&self, count: usize) {
        self.archived.fetch_add(count, Ordering::Relaxed);
    }
    async fn handle_actionable(
        &self,
        item: ActionableMessage,
        client: &LarkClient,
    ) -> Result<(), PollError> {
        client
            .archive()
            .mark_done(&item.message.message_id, "captured")
            .await?;
        self.targets.send(item).unwrap();
        Ok(())
    }
}

struct HandleAction<F>(F);

#[async_trait]
impl<F, Fut> Handler for HandleAction<F>
where
    F: Fn(ActionableMessage, LarkClient) -> Fut + Send + Sync,
    Fut: Future<Output = Result<(), PollError>> + Send,
{
    fn on_messages_archived(&self, _: usize) {}

    async fn handle_actionable(
        &self,
        item: ActionableMessage,
        client: &LarkClient,
    ) -> Result<(), PollError> {
        (self.0)(item, client.clone()).await
    }
}

fn start_polling(
    client: &LarkClient,
    handler: impl Handler + 'static,
) -> (
    oneshot::Sender<()>,
    JoinHandle<Result<(), PollError>>,
    mpsc::UnboundedReceiver<PollStatus>,
) {
    let client = client.clone();
    let (events, states) = mpsc::unbounded_channel();
    let (stop, stopped) = oneshot::channel();
    let run = tokio::spawn(async move {
        client
            .run_identified(
                Arc::new(handler),
                move |state| events.send(state).unwrap(),
                async {
                    let _ = stopped.await;
                },
            )
            .await
    });
    (stop, run, states)
}

async fn poll_result<T>(future: impl Future<Output = T>) -> T {
    time::timeout(Duration::from_secs(5), future)
        .await
        .expect("Lark fixture did not finish")
}

async fn advance_poll_clock(seconds: u64) {
    // Resume before waiting for subprocesses so their deadlines use real time.
    time::pause();
    time::advance(Duration::from_secs(seconds)).await;
    time::resume();
}

#[tokio::test]
async fn a_poll_tick_reschedules_a_chat_already_being_handled() {
    let fake = Fake::new();
    fake.output(
        "chats",
        json!({"chats":[{"chat_id":"oc","chat_mode":"p2p"}]}),
    );
    fake.output(
        "messages-oc",
        json!({"messages":[raw("first","ou_peer","question")]}),
    );
    let client = LarkClient::open(fake.config()).await.unwrap();
    let release = Arc::new(Notify::new());
    let (targets, mut next) = mpsc::unbounded_channel();
    let (stop, run, _states) = start_polling(
        &client,
        HandleAction({
            let release = release.clone();
            move |item: ActionableMessage, client: LarkClient| {
                let (targets, release) = (targets.clone(), release.clone());
                async move {
                    let id = item.message.message_id;
                    targets.send(id.clone()).unwrap();
                    if id == "first" {
                        release.notified().await;
                    }
                    client.archive().mark_done(&id, "captured").await?;
                    Ok(())
                }
            }
        }),
    );
    assert_eq!(poll_result(next.recv()).await.as_deref(), Some("first"));
    fake.output(
        "messages-oc",
        json!({"messages":[raw("second","ou_peer","new question")]}),
    );
    advance_poll_clock(client.config().poll_interval_secs).await;
    let archive = client.archive();
    poll_result(async {
        while archive.action("second").await.unwrap().is_none() {
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    // A retryable action will be picked up only if the poll requested a rerun.
    archive
        .record_failure(
            "second",
            Assessment::default(),
            "reply".into(),
            "temporary".into(),
            true,
            true,
        )
        .await
        .unwrap();
    release.notify_one();
    assert_eq!(poll_result(next.recv()).await.as_deref(), Some("second"));
    assert_eq!(
        fake.calls().iter().filter(|call| *call == "chats").count(),
        2
    );
    stop.send(()).unwrap();
    poll_result(run).await.unwrap().unwrap();
}

#[tokio::test]
async fn pre_send_peer_update_runs_pending_action_without_waiting_for_another_poll_tick() {
    let fake = Fake::new();
    fake.output(
        "chats",
        json!({"chats":[{"chat_id":"oc","chat_mode":"p2p"}]}),
    );
    fake.output(
        "messages-oc",
        json!({"messages":[raw("first","ou_peer","question")]}),
    );
    let client = LarkClient::open(fake.config()).await.unwrap();
    let release = Arc::new(Notify::new());
    let (targets, mut next) = mpsc::unbounded_channel();
    let (stop, run, _states) = start_polling(
        &client,
        HandleAction({
            let release = release.clone();
            move |item: ActionableMessage, client: LarkClient| {
                let (targets, release) = (targets.clone(), release.clone());
                async move {
                    let id = &item.message.message_id;
                    targets.send(id.clone()).unwrap();
                    if id == "first" {
                        release.notified().await;
                        assert_eq!(
                            client.pre_send_check(&item, true).await?,
                            PreSendDecision::PeerSentNewMessage
                        );
                    }
                    client.archive().mark_done(id, "captured").await?;
                    Ok(())
                }
            }
        }),
    );
    assert_eq!(poll_result(next.recv()).await.as_deref(), Some("first"));
    fake.output(
        "messages-oc",
        json!({"messages":[raw("second","ou_peer","updated question")]}),
    );
    release.notify_one();
    assert_eq!(poll_result(next.recv()).await.as_deref(), Some("second"));
    assert_eq!(
        fake.calls().iter().filter(|call| *call == "chats").count(),
        1
    );
    stop.send(()).unwrap();
    poll_result(run).await.unwrap().unwrap();
}

#[tokio::test]
async fn a_transient_handler_error_keeps_poll_status_and_retries_at_the_normal_tick() {
    let fake = Fake::new();
    fake.output(
        "chats",
        json!({"chats":[{"chat_id":"oc","chat_mode":"p2p"}]}),
    );
    fake.output(
        "messages-oc",
        json!({"messages":[raw("target","ou_peer","question")]}),
    );
    fake.error("reply", 7, json!({"type":"rate_limit","retry_after":10}));
    let client = LarkClient::open(fake.config()).await.unwrap();
    let (attempts, mut next) = mpsc::unbounded_channel();
    let (stop, run, mut states) = start_polling(
        &client,
        HandleAction(move |item, client: LarkClient| {
            let attempts = attempts.clone();
            async move {
                let result = client
                    .send_auto_reply(&item, "verified", Assessment::default())
                    .await;
                attempts.send(result.is_ok()).unwrap();
                result.map(|_| ())
            }
        }),
    );
    assert!(matches!(
        poll_result(states.recv()).await,
        Some(PollStatus::Connected { .. })
    ));
    assert_eq!(poll_result(next.recv()).await, Some(false));
    let archive = client.archive();
    assert_eq!(
        archive.action("target").await.unwrap().unwrap().status,
        ActionStatus::Failed
    );
    assert!(!archive.has_pending("oc", None).await.unwrap());
    assert!(
        time::timeout(Duration::from_millis(100), states.recv())
            .await
            .is_err()
    );
    assert!(next.try_recv().is_err());
    assert_eq!(
        fake.calls().iter().filter(|call| *call == "chats").count(),
        1
    );

    fs::remove_file(fake.0.join("reply.exit")).unwrap();
    advance_poll_clock(client.config().poll_interval_secs).await;
    assert_eq!(poll_result(next.recv()).await, Some(true));
    assert_eq!(
        archive.action("target").await.unwrap().unwrap().status,
        ActionStatus::Replied
    );
    assert!(states.try_recv().is_err());
    stop.send(()).unwrap();
    poll_result(run).await.unwrap().unwrap();
}

#[tokio::test]
async fn poll_tick_skips_one_local_chat_failure_and_keeps_healthy_chats_ready() {
    let fake = Fake::new();
    fake.output(
        "chats",
        json!({"chats":[{"chat_id":"broken"},{"chat_id":"healthy","chat_mode":"p2p"}]}),
    );
    fake.error(
        "messages-broken",
        2,
        json!({"type":"validation","message":"invalid chat"}),
    );
    fake.output(
        "messages-healthy",
        json!({"messages":[raw("target","ou_peer","question")]}),
    );
    let client = LarkClient::open(fake.config()).await.unwrap();
    let identity = client.identify().await.unwrap();
    let (ready, error) = client.poll_tick(true, &identity).await.unwrap();
    assert_eq!(ready, ["healthy"]);
    assert!(error.is_none(), "{error:?}");
    assert!(client.archive().has_pending("healthy", None).await.unwrap());
    assert!(
        !client
            .archive()
            .has_pending("healthy", Some("target"))
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn a_transient_chat_poll_failure_advances_the_full_sweep_deadline() {
    let fake = Fake::new();
    fake.output(
        "chats",
        json!({"chats":[{"chat_id":"hot"},{"chat_id":"cold"}]}),
    );
    fake.error(
        "messages-cold",
        7,
        json!({"type":"rate_limit","retry_after":10}),
    );
    let client = LarkClient::open(LarkConfig {
        fast_poll_chats: 1,
        ..fake.config()
    })
    .await
    .unwrap();
    // A known cold chat is selected on full sweeps.
    client
        .archive()
        .ingest(chat("cold", "group"), Vec::new(), Some(12345))
        .await
        .unwrap();
    let (targets, _next) = mpsc::unbounded_channel();
    let (stop, run, mut states) = start_polling(
        &client,
        Capture {
            archived: AtomicUsize::new(0),
            targets,
        },
    );
    assert!(matches!(
        poll_result(states.recv()).await,
        Some(PollStatus::Connected { .. })
    ));
    assert!(matches!(
        poll_result(states.recv()).await,
        Some(PollStatus::Retrying {
            error: PollError::Transient { .. },
            ..
        })
    ));
    advance_poll_clock(10).await;
    assert!(matches!(
        poll_result(states.recv()).await,
        Some(PollStatus::Connected { .. })
    ));
    let calls = fake.calls();
    assert_eq!(
        calls.iter().filter(|call| *call == "messages-hot").count(),
        2
    );
    assert_eq!(
        calls.iter().filter(|call| *call == "messages-cold").count(),
        1
    );
    stop.send(()).unwrap();
    poll_result(run).await.unwrap().unwrap();
}

#[tokio::test]
async fn run_archives_all_messages_collapses_actionable_bursts_and_stops() {
    let fake = Fake::new();
    fake.output(
        "chats",
        json!({"chats":[{"chat_id":"oc","chat_mode":"p2p"}]}),
    );
    fake.output(
        "messages-oc",
        json!({"messages":[raw("one","ou_peer","first"),raw("two","ou_peer","latest ![Image](img_archived)")]}),
    );
    let client = LarkClient::open(fake.config()).await.unwrap();
    let (targets, mut next) = mpsc::unbounded_channel();
    let handler = Arc::new(Capture {
        archived: AtomicUsize::new(0),
        targets,
    });
    let (states, mut status) = mpsc::unbounded_channel();
    let (stop, stopped) = oneshot::channel();
    let run = tokio::spawn({
        let handler = handler.clone();
        let client = client.clone();
        async move {
            client
                .run_identified(
                    handler,
                    move |state| {
                        states.send(state).unwrap();
                    },
                    async {
                        let _ = stopped.await;
                    },
                )
                .await
        }
    });
    assert!(matches!(
        time::timeout(Duration::from_secs(5), status.recv())
            .await
            .unwrap(),
        Some(PollStatus::Connected { .. })
    ));
    let item = time::timeout(Duration::from_secs(5), next.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(item.message.message_id, "two");
    assert_eq!(item.context[0].message_id, "one");
    assert_eq!(handler.archived.load(Ordering::Relaxed), 2);
    let attachment = client
        .archive()
        .show_context("two", 0, 0)
        .await
        .unwrap()
        .unwrap()
        .attachments
        .remove(0);
    assert_eq!(attachment.key, "img_archived");
    assert_eq!(attachment.path.extension().unwrap(), "png");
    assert!(attachment.path.is_file());
    assert_eq!(
        client
            .archive()
            .action("one")
            .await
            .unwrap()
            .unwrap()
            .status,
        ActionStatus::Done
    );
    stop.send(()).unwrap();
    run.await.unwrap().unwrap();
}

#[tokio::test]
async fn run_reports_retry_delay_and_returns_terminal_auth_and_missing_cli() {
    let fake = Fake::new();
    fake.error("chats", 7, json!({"type":"rate_limit","retry_after":15}));
    let client = LarkClient::open(fake.config()).await.unwrap();
    let (targets, _) = mpsc::unbounded_channel();
    let handler = Arc::new(Capture {
        archived: AtomicUsize::new(0),
        targets,
    });
    let (states, mut status) = mpsc::unbounded_channel();
    let (stop, stopped) = oneshot::channel();
    let run = tokio::spawn({
        let handler = handler.clone();
        async move {
            client
                .run_identified(
                    handler,
                    move |state| {
                        states.send(state).unwrap();
                    },
                    async {
                        let _ = stopped.await;
                    },
                )
                .await
        }
    });
    assert!(matches!(
        status.recv().await.unwrap(),
        PollStatus::Connected { .. }
    ));
    let retry = time::timeout(Duration::from_secs(5), status.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(retry, PollStatus::Retrying {error: PollError::Transient {..}, retry_at}
        if retry_at.duration_since(SystemTime::now()).unwrap() > Duration::from_secs(14))
    );
    stop.send(()).unwrap();
    run.await.unwrap().unwrap();

    fake.error("whoami", 4, json!({}));
    let client = LarkClient::open(fake.config()).await.unwrap();
    assert!(matches!(
        client
            .run_identified(handler.clone(), |_| {}, std::future::pending())
            .await,
        Err(PollError::Unauthorized(_))
    ));
    let missing = LarkClient::open(LarkConfig {
        command: fake.0.join("missing"),
        ..fake.config()
    })
    .await
    .unwrap();
    assert!(matches!(
        missing
            .run_identified(handler, |_| {}, std::future::pending())
            .await,
        Err(PollError::CliMissing)
    ));
}

#[tokio::test]
async fn pre_send_fails_closed_on_incomplete_pages_and_a_changed_cli_user() {
    let fake = Fake::new();
    let client = LarkClient::open(fake.config()).await.unwrap();
    let target = seed(&client, &chat("oc", "p2p"), "target").await;
    fake.output(
        "messages-oc",
        json!({"has_more":true,"messages":[raw("target","ou_peer","question")]}),
    );
    let result = client
        .send_auto_reply(&target, "verified answer", Assessment::default())
        .await;
    assert!(matches!(result, Err(PollError::Transient { .. })));
    assert_eq!(
        client
            .archive()
            .action("target")
            .await
            .unwrap()
            .unwrap()
            .retry_count,
        1
    );
    assert_eq!(fake.args("messages-oc")[14], "64");
    assert!(!fake.calls().contains(&"reply".to_owned()));

    fake.set(
        "whoami",
        json!({"onBehalfOf":{"openId":"ou_different","userName":"其他账户"}}),
    );
    let result = client.pre_send_check(&target, true).await;
    assert!(matches!(result, Err(PollError::Unauthorized(_))));
    let reopened = LarkClient::open(fake.config()).await.unwrap();
    assert!(matches!(
        reopened.identify().await,
        Err(PollError::Unauthorized(_))
    ));
    assert!(!fake.calls().contains(&"reply".to_owned()));
}

#[tokio::test]
async fn pre_send_ignores_unrelated_group_chat_but_blocks_another_explicit_mention() {
    let fake = Fake::new();
    let client = LarkClient::open(LarkConfig {
        pre_send_min_interval_secs: 0,
        ..fake.config()
    })
    .await
    .unwrap();
    let owner = client.identify().await.unwrap();
    let c = chat("group", "group");
    let mut original = raw("target", "ou_peer", "Can you confirm?");
    original["mentions"] = json!([{"id":"ou_owner"}]);
    let bystander = raw("bystander", "ou_other", "unrelated");
    fake.output(
        "messages-group",
        json!({"messages":[original.clone(),bystander.clone()]}),
    );
    let page = LarkCli::new(fake.config())
        .list_messages(&c, 0, 4, &owner)
        .await
        .unwrap();
    let mut saved = client
        .archive()
        .ingest(c, page.messages, None)
        .await
        .unwrap();
    let item = ActionableMessage {
        message: saved.remove(0),
        context: Vec::new(),
    };
    assert_eq!(
        client.pre_send_check(&item, true).await.unwrap(),
        PreSendDecision::Proceed
    );
    let mut mention = raw("new_mention", "ou_other", "@owner newer context");
    mention["mentions"] = json!([{"id":"ou_owner"}]);
    fake.output(
        "messages-group",
        json!({"messages":[original,bystander,mention]}),
    );
    assert_eq!(
        client.pre_send_check(&item, true).await.unwrap(),
        PreSendDecision::PeerSentNewMessage
    );
}

#[tokio::test]
async fn clients_sharing_an_archive_serialize_competing_owner_and_automatic_replies() {
    let fake = Fake::new();
    let host = LarkClient::open(fake.config()).await.unwrap();
    let terminal = LarkClient::open(fake.config()).await.unwrap();
    let chat = chat("oc", "p2p");
    let target = seed(&host, &chat, "om_reply_once").await;
    let (manual, automatic) = tokio::join!(
        terminal.send_manual_reply(&target, "Approved exact reply"),
        host.send_auto_reply(&target, "Verified reply", Assessment::default()),
    );
    let (manual, automatic) = (manual.unwrap(), automatic.unwrap());
    let (sent, blocked) = if matches!(manual, ReplyOutcome::Sent(_)) {
        (manual, automatic)
    } else {
        (automatic, manual)
    };
    assert_eq!(sent, ReplyOutcome::Sent("om_sent".into()));
    assert_eq!(
        blocked,
        ReplyOutcome::Blocked(PreSendDecision::AlreadyHandled)
    );
    assert_eq!(
        fake.calls().iter().filter(|&name| name == "reply").count(),
        1
    );
    let action = host
        .archive()
        .action("om_reply_once")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&fake.args("reply")[9]).unwrap()["text"].as_str(),
        action.reply_text.as_deref()
    );
}

#[test]
fn downloaded_hard_links_are_never_published() {
    let fake = Fake::new();
    let root = fake.0.join("attachments");
    let download = resources::DownloadDir::new(&root).unwrap();
    let other = fake.0.join("other.txt");
    fs::write(&other, b"private").unwrap();
    fs::hard_link(&other, root.join(download.output())).unwrap();
    let resource = resources::Resource {
        key: "test",
        kind: "file",
        name: "a.txt",
    };
    let error = download.save("id", &resource, 1024).unwrap_err();
    assert!(error.to_string().contains("hard link"), "{error}");
}

#[cfg(windows)]
#[tokio::test]
async fn archive_and_attachments_exclude_inherited_public_access() {
    let fake = Fake::new();
    let dir = fake.0.join("lark");
    let _archive = LarkArchive::open(&dir).await.unwrap();
    let root = dir.join("attachments");
    let download = resources::DownloadDir::new(&root).unwrap();
    let path = root.join(download.output());
    fs::write(&path, b"fixture").unwrap();
    let resource = resources::Resource {
        key: "test",
        kind: "file",
        name: "a.txt",
    };
    let (file, _) = download.save("id", &resource, 1024).unwrap();
    for item in [
        &dir,
        &dir.join("archive.db"),
        &root,
        path.parent().unwrap(),
        &file,
        &dir.join("archive.db-wal"),
        &dir.join("archive.db-shm"),
    ] {
        let output = std::process::Command::new(
            PathBuf::from(std::env::var_os("SystemRoot").unwrap())
                .join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
        )
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-Acl -LiteralPath $env:ITEM).Sddl",
        ])
        .env_remove("PSModulePath")
        .env("ITEM", item)
        .output()
        .unwrap();
        let acl = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.status.success() && acl.contains(";;;SY)") && acl.contains(";;;BA)"),
            "{item:?} {acl}"
        );
        assert!(
            !["WD", "AU", "BU"]
                .iter()
                .any(|who| acl.contains(&format!(";;;{who})"))),
            "{acl}"
        );
    }
}
