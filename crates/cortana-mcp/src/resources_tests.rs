use std::{fs::File, sync::Arc};

use cortana_core::LlmRequest;
use serde_json::json;

use super::*;
use crate::{
    config::{ApprovalDefault, ServerConfig},
    policy::Approval,
    testing::{FakeConnector, Harness, Offer, TempDir, server, settle},
};

const TODAY: &str = "notes://inbox/today.md";
const WEEK: &str = "notes://week/{week}";

fn today() -> Resource {
    Resource::new(TODAY, "today")
        .with_title("Today's notes")
        .with_description("Notes written today.")
        .with_mime_type("text/markdown")
        .with_size(512)
}

fn week() -> ResourceTemplate {
    ResourceTemplate::new(WEEK, "week")
        .with_title("Weekly notes")
        .with_description("The notes of one ISO week.")
        .with_mime_type("text/markdown")
}

/// Three listed resources, one template, and contents for `today` and two weeks.
fn offer(offer: &mut Offer) {
    offer.resources = Some(vec![
        today(),
        Resource::new("notes://inbox/big.txt", "big")
            .with_mime_type("text/plain")
            .with_size(5_000),
        Resource::new("notes://files/photo.png", "photo")
            .with_mime_type("image/png")
            .with_size(3 * 1_024 * 1_024),
    ]);
    offer.templates = vec![week()];
    for (uri, text) in [
        (TODAY, "# Today"),
        ("notes://week/42", "week 42"),
        ("notes://week/43", "week 43"),
        ("notes://other/x", "other"),
    ] {
        offer
            .contents
            .insert(uri.to_owned(), vec![ResourceContents::text(text, uri)]);
    }
}

fn notes() -> (Harness, Arc<FakeConnector>) {
    notes_with(|_| {}, |_| {})
}

fn notes_with(
    edit: impl FnOnce(&mut ServerConfig),
    change: impl FnOnce(&mut Offer),
) -> (Harness, Arc<FakeConnector>) {
    let connector = FakeConnector::new(&["list_notes"]);
    connector.offer(|current| {
        offer(current);
        change(current);
    });
    let mut config = server("notes");
    edit(&mut config);
    (Harness::new(vec![config], connector.clone()), connector)
}

/// A server that reads any URI without asking.
fn allowing(change: impl FnOnce(&mut Offer)) -> (Harness, Arc<FakeConnector>) {
    notes_with(
        |config| config.policy.approval = ApprovalDefault::Allow,
        change,
    )
}

fn read(uri: &str) -> Value {
    json!({"server": "notes", "uri": uri})
}

fn search(query: &str) -> Value {
    json!({"kind": "resource", "query": query})
}

/// The audit events of reads, without their durations.
async fn reads(harness: &Harness) -> Vec<Value> {
    let mut events = harness.events("mcp_read").await;
    for event in &mut events {
        let duration = event
            .as_object_mut()
            .unwrap()
            .remove("duration_ms")
            .unwrap();
        assert!(duration.is_u64(), "{duration}");
    }
    events
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn templates_match_any_text_for_each_expression() {
    assert!(matches("notes://week/{week}", "notes://week/42"));
    assert!(matches("file:///{path}", "file:///a/b/c.txt"));
    assert!(matches("notes://{id}/body", "notes://42/body"));
    assert!(!matches("notes://{id}/body", "notes://42/meta"));
    assert!(matches("notes://{a}-{b}", "notes://x-y"));
    assert!(!matches("notes://{a}-{b}", "notes://xy"));
    // Anchored at both ends, and case-sensitive.
    assert!(!matches("notes://{id}", "other:notes://1"));
    assert!(!matches("notes://{id}.md", "notes://1.md.bak"));
    assert!(!matches("Notes://{id}", "notes://1"));
    // Expressions may match nothing, and the literal text around them never overlaps.
    assert!(matches("notes://{id}", "notes://"));
    assert!(!matches("ab{x}ba", "aba"));
    assert!(matches("ab{x}ba", "abba"));
    // Glob characters and an unclosed brace are literal.
    assert!(matches("x://a*b?", "x://a*b?"));
    assert!(!matches("x://a*b", "x://aXb"));
    assert!(matches("x://{id", "x://{id"));
    assert!(!matches("x://{id", "x://1"));
    // Without expressions the template is the URI.
    assert!(matches("x://a", "x://a"));
    assert!(!matches("x://a", "x://ab"));
}

#[test]
fn uris_need_a_scheme_and_uri_characters() {
    for uri in [
        "notes://week/42",
        "file:///a%20b.txt",
        "urn:isbn:0451450523",
        "git+ssh://host/repo?x=1#top",
    ] {
        assert!(is_uri(uri), "{uri}");
    }
    for text in [
        "week/42", "1x://a", ":a", "x://a b", "x://a%2", "x://a%zz", "x://ü", "x://a\nb",
    ] {
        assert!(!is_uri(text), "{text:?}");
    }
}

#[test]
fn the_first_matching_template_wins() {
    let templates = vec![
        ResourceTemplate::new("notes://week/{week}", "week"),
        ResourceTemplate::new("notes://{path}", "any"),
    ];
    let name = |uri| template_for(&templates, uri).map(|template| template.name.as_str());
    assert_eq!(name("notes://week/42"), Some("week"));
    assert_eq!(name("notes://inbox"), Some("any"));
    assert_eq!(name("other://inbox"), None);
    // Not a URI, so no template applies.
    assert_eq!(name("notes://week/4 2"), None);
}

#[test]
fn sizes_round_up_to_kb_or_tenths_of_mb() {
    assert_eq!(size_text(0), "0 KB");
    assert_eq!(size_text(1), "1 KB");
    assert_eq!(size_text(1_024), "1 KB");
    assert_eq!(size_text(1_025), "2 KB");
    assert_eq!(size_text(1_024 * 1_023), "1023 KB");
    assert_eq!(size_text(1_024 * 1_023 + 1), "1.0 MB");
    assert_eq!(size_text(1_024 * 1_024), "1.0 MB");
    assert_eq!(size_text(1_024 * 1_024 + 1), "1.1 MB");
    assert_eq!(size_text(50 * 1_024 * 1_024 + 1), "50.1 MB");
}

#[test]
fn text_and_unknown_types_over_the_limit_will_be_truncated() {
    assert!(will_truncate(None, 2_000, 1_000));
    assert!(will_truncate(Some("text/plain"), 2_000, 1_000));
    assert!(will_truncate(Some("TEXT/HTML"), 2_000, 1_000));
    assert!(!will_truncate(Some("text/plain"), 1_000, 1_000));
    assert!(!will_truncate(Some("image/png"), 2_000, 1_000));
}

#[test]
fn file_names_keep_safe_characters_of_the_last_segment() {
    assert_eq!(file_name("notes://files/photo.png"), "photo.png");
    assert_eq!(file_name("notes://files/my photo?.png"), "my_photo_.png");
    assert_eq!(file_name("notes://files/"), "resource");
    assert_eq!(file_name("urn:x:y"), "urn_x_y");
    assert_eq!(file_name(&format!("x://{}", "a".repeat(300))).len(), 100);
}

#[test]
fn binary_files_are_private() {
    let dir = TempDir::new();
    let root = dir.path("resources");
    let path = write_binary(&root, "notes", "notes://files/photo.png", b"png").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"png");
    assert_eq!(path.parent().unwrap(), root.join("notes"));
    let name = path.file_name().unwrap().to_str().unwrap();
    let (prefix, rest) = name.split_once('-').unwrap();
    assert_eq!(rest, "photo.png");
    assert_eq!(prefix.len(), 12);
    assert!(prefix.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(&root.join("notes")), 0o700);
    assert_eq!(mode(&root), 0o700);

    // The same bytes land in the same file.
    let again = write_binary(&root, "notes", "notes://files/photo.png", b"png").unwrap();
    assert_eq!(again, path);
}

#[test]
fn prune_removes_week_old_files_one_level_deep() {
    let dir = TempDir::new();
    let root = dir.path("resources");
    fs::create_dir_all(root.join("notes/deep")).unwrap();
    let now = SystemTime::now();
    let eight_days = now - Duration::from_secs(8 * 24 * 60 * 60);
    let files = [
        ("old-top", eight_days),
        ("notes/old", eight_days),
        ("notes/new", now - Duration::from_secs(6 * 24 * 60 * 60)),
        ("notes/deep/old", eight_days),
    ];
    for (name, modified) in files {
        let file = File::create(root.join(name)).unwrap();
        file.set_modified(modified).unwrap();
    }
    prune(&root, now);
    let exists = |name| root.join(name).exists();
    assert!(!exists("old-top"));
    assert!(!exists("notes/old"));
    assert!(exists("notes/new"));
    assert!(exists("notes/deep/old"));
}

#[test]
fn blobs_may_contain_line_breaks() {
    assert_eq!(decode("aGVs\nbG8=\r\n").unwrap(), b"hello");
    assert!(decode("not base64!").is_err());
}

#[tokio::test]
async fn search_ranks_resources_and_templates() {
    let (harness, _) = notes();
    let text = harness.search(search("notes")).await.unwrap();
    assert_eq!(
        text,
        "notes: 4 resources match \"notes\"\n\
         - notes://inbox/today.md \"Today's notes\" text/markdown ~1 KB — Notes written today.\n\
         - template notes://week/{week} \"Weekly notes\" text/markdown — The notes of one ISO week.\n\
         - notes://inbox/big.txt \"big\" text/plain ~5 KB (likely truncated on read)\n\
         - notes://files/photo.png \"photo\" image/png ~3.0 MB"
    );

    let text = harness
        .search(json!({"kind": "resource", "query": "notes", "limit": 2}))
        .await
        .unwrap();
    assert!(
        text.ends_with(
            "\n\nShowing 2 of 4 matching resources. Narrow the query or raise limit (at most 20)."
        ),
        "{text}"
    );
}

#[tokio::test]
async fn search_counts_a_matching_template_for_its_resources() {
    let (harness, _) = notes_with(
        |_| {},
        |offer| {
            let listed = Resource::new("notes://week/41", "w41");
            offer.resources.as_mut().unwrap().push(listed);
        },
    );
    let text = harness.search(search("iso")).await.unwrap();
    assert_eq!(
        text,
        "notes: 2 resources match \"iso\"\n\
         - notes://week/41 \"w41\"\n\
         - template notes://week/{week} \"Weekly notes\" text/markdown — The notes of one ISO week."
    );
}

#[tokio::test]
async fn search_breaks_ties_by_priority_then_name() {
    let (harness, _) = notes_with(
        |_| {},
        |offer| {
            let ranked =
                json!({"uri": "notes://z", "name": "zeta", "annotations": {"priority": 0.9}});
            offer.resources = Some(vec![
                Resource::new("notes://a", "alpha"),
                serde_json::from_value(ranked).unwrap(),
                Resource::new("notes://b", "beta"),
            ]);
            offer.templates.clear();
        },
    );
    let text = harness
        .search(json!({"kind": "resource", "server": "notes"}))
        .await
        .unwrap();
    assert_eq!(
        text,
        "notes: 3 resources\n- notes://z \"zeta\"\n- notes://a \"alpha\"\n- notes://b \"beta\""
    );
}

#[tokio::test]
async fn search_reports_the_listing_cap() {
    let (harness, connector) = notes_with(
        |_| {},
        |offer| {
            offer.resources = Some(
                (0..205)
                    .map(|i| Resource::new(format!("notes://n/{i:03}"), format!("n{i:03}")))
                    .collect(),
            );
            offer.templates.clear();
            offer.page_size = 50;
        },
    );
    let cap = "notes: searched only the first 200 resources (cap 200 per server); the server \
               has more, and no query here can reach them. Use a template or a notes tool instead.";
    let text = harness.search(search("n199")).await.unwrap();
    assert_eq!(
        text,
        format!("notes: 1 resources match \"n199\"\n- notes://n/199 \"n199\"\n{cap}")
    );
    let text = harness.search(search("n204")).await.unwrap();
    assert_eq!(
        text,
        format!(
            "{cap}\n\nNo resources match \"n204\". Try fewer or other words, or omit query and \
             give server to list its resources."
        )
    );
    // Discovery lists one page, then each search four.
    assert_eq!(connector.link(0).pages(), 9);
}

#[tokio::test]
async fn search_skips_servers_without_resources() {
    let (harness, _) = notes_with(|_| {}, |offer| offer.resources = None);
    let text = harness.search(json!({"kind": "resource"})).await.unwrap();
    assert_eq!(text, "No resources are available.");
}

#[tokio::test]
async fn search_explains_resources_turned_off() {
    let (harness, connector) = notes_with(|config| config.resources = false, |_| {});
    let text = harness
        .search(json!({"kind": "resource", "server": "notes"}))
        .await
        .unwrap();
    assert_eq!(text, "Resources are turned off for server 'notes'.");
    let text = harness.search(json!({"kind": "resource"})).await.unwrap();
    assert_eq!(text, "No resources are available.");
    assert_eq!(connector.connects(), 0);
    let error = harness
        .search(json!({"kind": "resource", "server": "notez"}))
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "Unknown MCP server 'notez'. Configured servers: notes."
    );
}

#[tokio::test]
async fn read_returns_a_listed_resource_without_asking() {
    let (harness, connector) = notes();
    assert_eq!(harness.read(read(TODAY)).await.unwrap(), "# Today");
    assert!(harness.owner.asked().is_empty());
    assert_eq!(connector.link(0).reads(), [TODAY]);
    assert_eq!(
        reads(&harness).await,
        [json!({
            "server": "notes", "uri": TODAY, "template": null, "approval": "read_only",
            "is_error": false, "error_code": null
        })]
    );
}

#[tokio::test]
async fn read_asks_for_a_template_uri_and_always_covers_the_template() {
    let (harness, _) = notes();
    harness.owner.answer(Approval::AllowAlways);
    assert_eq!(
        harness.read(read("notes://week/42")).await.unwrap(),
        "week 42"
    );
    assert_eq!(
        harness.read(read("notes://week/43")).await.unwrap(),
        "week 43"
    );
    assert_eq!(harness.owner.asked(), ["notes://week/42"]);
    assert_eq!(
        harness.mcp.status().approvals,
        ["notes@notes://week/{week}"]
    );
    let approvals = reads(&harness)
        .await
        .into_iter()
        .map(|event| (event["template"].clone(), event["approval"].clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        approvals,
        [
            (json!(WEEK), json!("owner_always")),
            (json!(WEEK), json!("always")),
        ]
    );
}

#[tokio::test]
async fn read_asks_again_after_the_template_changes() {
    let (harness, connector) = notes();
    harness.owner.answer(Approval::AllowAlways);
    harness.read(read("notes://week/42")).await.unwrap();
    harness.mcp.shutdown().await;

    connector.offer(|offer| {
        offer.templates = vec![week().with_description("The notes of one week, and more.")];
    });
    let reopened = harness.reopen(vec![server("notes")], connector);
    reopened.owner.answer(Approval::Allow);
    reopened.read(read("notes://week/42")).await.unwrap();
    assert_eq!(reopened.owner.asked(), ["notes://week/42"]);
}

#[tokio::test]
async fn read_asks_for_an_unlisted_uri() {
    let (harness, connector) = notes();
    harness.owner.answer(Approval::Deny(None));
    let error = harness.read(read("notes://other/x")).await.unwrap_err();
    assert_eq!(error, "The owner denied this read.");
    assert!(connector.link(0).reads().is_empty());

    harness.owner.answer(Approval::AllowAlways);
    assert_eq!(
        harness.read(read("notes://other/x")).await.unwrap(),
        "other"
    );
    assert_eq!(harness.mcp.status().approvals, ["notes@notes://other/x"]);
    assert_eq!(
        reads(&harness).await,
        [
            json!({
                "server": "notes", "uri": "notes://other/x", "template": null,
                "approval": "denied", "is_error": true, "error_code": null
            }),
            json!({
                "server": "notes", "uri": "notes://other/x", "template": null,
                "approval": "owner_always", "is_error": false, "error_code": null
            }),
        ]
    );
}

#[tokio::test]
async fn read_follows_resource_globs() {
    let (harness, _) = notes_with(
        |config| {
            config.policy.ask = vec!["resource:notes://inbox/*".to_owned()];
            config.policy.allow = vec!["resource:notes://other/*".to_owned()];
        },
        |_| {},
    );
    harness.owner.answer(Approval::Allow);
    harness.read(read(TODAY)).await.unwrap();
    harness.read(read("notes://other/x")).await.unwrap();
    assert_eq!(harness.owner.asked(), [TODAY]);
    let approvals = reads(&harness)
        .await
        .into_iter()
        .map(|event| event["approval"].clone())
        .collect::<Vec<_>>();
    assert_eq!(approvals, [json!("owner"), json!("config")]);
}

#[tokio::test]
async fn read_is_refused_when_resources_are_off() {
    let (harness, connector) = notes_with(|config| config.resources = false, |_| {});
    let error = harness.read(read(TODAY)).await.unwrap_err();
    assert_eq!(error, "Resources are turned off for MCP server 'notes'.");
    assert_eq!(connector.connects(), 0);
    assert!(harness.owner.asked().is_empty());
}

#[tokio::test]
async fn read_rejects_bad_arguments() {
    let (harness, _) = notes();
    let error = harness.read(read("  ")).await.unwrap_err();
    assert_eq!(error, "uri must not be empty.");
    let error = harness
        .read(json!({"server": "notez", "uri": TODAY}))
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "Unknown MCP server 'notez'. Configured servers: notes."
    );
    let error = harness
        .read(json!({"server": "notes", "uri": TODAY, "extra": 1}))
        .await
        .unwrap_err();
    assert!(error.contains("unknown field `extra`"), "{error}");
}

#[tokio::test]
async fn read_writes_binary_resources_to_disk() {
    let png = b"\x89PNG\r\n\x1a\nfake".to_vec();
    let (harness, _) = notes_with(
        |_| {},
        |offer| {
            let blob = ResourceContents::blob(STANDARD.encode(&png), "notes://files/photo.png")
                .with_mime_type("image/png");
            offer
                .contents
                .insert("notes://files/photo.png".to_owned(), vec![blob]);
        },
    );
    let text = harness.read(read("notes://files/photo.png")).await.unwrap();
    let rest = text.strip_prefix("binary resource written to ").unwrap();
    let (path, rest) = rest.split_once(" (").unwrap();
    assert_eq!(
        rest,
        "image/png, 1 KB); Cortana cannot read it — hand the path to Claude Code or the owner"
    );
    let path = Path::new(path);
    assert_eq!(fs::read(path).unwrap(), png);
    assert_eq!(path.parent().unwrap(), harness.dir.path("resources/notes"));
    assert!(path.to_str().unwrap().ends_with("-photo.png"), "{path:?}");
}

#[tokio::test]
async fn read_reads_text_blobs_and_saves_invalid_text() {
    let (harness, _) = allowing(|offer| {
        let text =
            ResourceContents::blob("aGVs\nbG8=", "notes://blob/text").with_mime_type("text/plain");
        let invalid = ResourceContents::blob(STANDARD.encode([0xff, 0xfe]), "notes://blob/bad")
            .with_mime_type("text/plain");
        let untyped = ResourceContents::blob(STANDARD.encode(b"\0"), "notes://blob/raw");
        offer
            .contents
            .insert("notes://blob/text".to_owned(), vec![text]);
        offer
            .contents
            .insert("notes://blob/bad".to_owned(), vec![invalid]);
        offer
            .contents
            .insert("notes://blob/raw".to_owned(), vec![untyped]);
    });
    assert_eq!(
        harness.read(read("notes://blob/text")).await.unwrap(),
        "hello"
    );
    let text = harness.read(read("notes://blob/bad")).await.unwrap();
    assert!(text.contains("-bad (text/plain, 1 KB); "), "{text}");
    let text = harness.read(read("notes://blob/raw")).await.unwrap();
    assert!(
        text.contains("-raw (application/octet-stream, 1 KB); "),
        "{text}"
    );
}

#[tokio::test]
async fn read_refuses_a_binary_over_50_mb_and_saves_nothing() {
    let (harness, _) = allowing(|offer| {
        // Each "AAAA" decodes to three zero bytes.
        let huge = "A".repeat(4 * (MAX_BINARY / 3 + 1));
        offer.contents.insert(
            "notes://files/huge.bin".to_owned(),
            vec![
                ResourceContents::blob(STANDARD.encode(b"small"), "notes://files/small.bin"),
                ResourceContents::blob(huge, "notes://files/huge.bin"),
            ],
        );
        offer.contents.insert(
            "notes://bad".to_owned(),
            vec![ResourceContents::blob("not base64!", "notes://bad")],
        );
    });
    let error = harness
        .read(read("notes://files/huge.bin"))
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "notes://files/huge.bin is 50.1 MB of binary data, over the 50 MB limit; Cortana did not \
         save it."
    );
    assert!(!harness.dir.path("resources").exists());
    let error = harness.read(read("notes://bad")).await.unwrap_err();
    assert_eq!(error, "Server 'notes' sent notes://bad as invalid base64.");
}

#[tokio::test]
async fn read_labels_each_part_of_a_result() {
    let (harness, _) = allowing(|offer| {
        let untyped = ResourceContents::TextResourceContents {
            uri: "notes://multi/2".to_owned(),
            mime_type: None,
            text: "b".to_owned(),
            meta: None,
        };
        offer.contents.insert(
            "notes://multi".to_owned(),
            vec![ResourceContents::text("a", "notes://multi/1"), untyped],
        );
        offer
            .contents
            .insert("notes://empty".to_owned(), Vec::new());
    });
    assert_eq!(
        harness.read(read("notes://multi")).await.unwrap(),
        "--- notes://multi/1 (text/plain) ---\na\n--- notes://multi/2 ---\nb"
    );
    assert_eq!(
        harness.read(read("notes://empty")).await.unwrap(),
        "Server 'notes' returned no contents for notes://empty."
    );
}

#[tokio::test]
async fn read_truncates_long_text() {
    let (harness, _) = allowing(|offer| {
        let long = ResourceContents::text("x".repeat(5_000), "notes://long");
        offer.contents.insert("notes://long".to_owned(), vec![long]);
    });
    let text = harness.read(read("notes://long")).await.unwrap();
    assert_eq!(text.chars().count(), 1_000);
    assert!(text.contains("…[truncated "), "{text}");
}

#[tokio::test]
async fn read_returns_server_errors_with_their_code() {
    let (harness, _) = allowing(|_| {});
    let error = harness.read(read("notes://missing")).await.unwrap_err();
    assert_eq!(error, "Mcp error: -32002: no resource notes://missing");
    let events = reads(&harness).await;
    assert_eq!(events[0]["approval"], "server");
    assert_eq!(events[0]["is_error"], true);
    assert_eq!(events[0]["error_code"], -32002);
}

#[tokio::test(start_paused = true)]
async fn read_times_out_and_fails_the_server() {
    let (harness, connector) = allowing(|_| {});
    // Discover first, so the timeout is the only timer the read starts.
    harness.search(json!({"query": "notes"})).await.unwrap();
    let error = harness.read(read("fake://slow")).await.unwrap_err();
    assert_eq!(
        error,
        "reading 'fake://slow' from 'notes' timed out after 300 s"
    );
    assert!(connector.link(0).terminated());
    assert_eq!(harness.mcp.status().servers[0].state, "failed");
    assert_eq!(harness.events("mcp_read").await[0]["duration_ms"], 300_000);
}

#[tokio::test]
async fn read_input_required_fails_and_notifies_once() {
    let (harness, _) = allowing(|_| {});
    let expected = "Server 'notes' asked for interactive input (elicitation) for reading \
                    fake://elicit. Cortana cannot answer it and has notified the owner. Do not \
                    retry this read.";
    assert_eq!(
        harness.read(read("fake://elicit")).await.unwrap_err(),
        expected
    );
    assert_eq!(
        harness.read(read("fake://elicit")).await.unwrap_err(),
        expected
    );
    settle().await;
    assert_eq!(
        harness.owner.notes(),
        [
            "MCP 服务器 notes 在读取 fake://elicit 时请求交互输入（elicitation）。Cortana \
             无法代答，这次读取已按失败返回。\n服务器的说明（不可信）：「Which week?」"
        ]
    );
    assert_eq!(
        harness.events("mcp_input_required").await,
        [
            json!({"server": "notes", "uri": "fake://elicit", "kinds": ["elicitation"]}),
            json!({"server": "notes", "uri": "fake://elicit", "kinds": ["elicitation"]}),
        ]
    );
    assert_eq!(reads(&harness).await[0]["is_error"], true);
}

#[tokio::test]
async fn the_catalog_marks_servers_with_resources() {
    let (harness, _) = notes();
    harness.search(search("notes")).await.unwrap();
    let mut request = LlmRequest {
        system: String::new(),
        messages: Vec::new(),
        user_images: Default::default(),
        tools: Vec::new(),
        disable_tool_calls: false,
    };
    harness
        .mcp
        .hook()
        .before_llm_call(&harness.ctx.run, &mut request)
        .await
        .unwrap();
    assert!(
        request.system.contains(" Read resources with mcp_read."),
        "{}",
        request.system
    );
    assert!(
        request
            .system
            .ends_with("- notes: 1 tool: list_notes; resources."),
        "{}",
        request.system
    );
}

#[tokio::test]
async fn templates_list_again_after_a_change_notice() {
    let (harness, connector) = notes();
    harness.search(search("week")).await.unwrap();
    let month = "notes://month/1";
    connector.offer(|offer| {
        offer.templates = vec![ResourceTemplate::new("notes://month/{month}", "month")];
        let text = ResourceContents::text("month 1", month);
        offer.contents.insert(month.to_owned(), vec![text]);
    });
    connector.link(0).notify();
    let found = harness.search(search("month")).await.unwrap();
    assert!(found.contains("template notes://month/{month}"), "{found}");

    // A read matches the templates as listed after the latest notice.
    connector.offer(|offer| {
        offer.templates = vec![ResourceTemplate::new("notes://month/{n}", "month")];
    });
    connector.link(0).notify();
    harness.owner.answer(Approval::AllowAlways);
    assert_eq!(harness.read(read(month)).await.unwrap(), "month 1");
    assert_eq!(harness.mcp.status().approvals, ["notes@notes://month/{n}"]);
    assert_eq!(connector.connects(), 1);
}

#[tokio::test]
async fn deferred_resources_resume_once_and_persist_template_or_uri_approvals() {
    let (harness, connector) = notes();
    let uri = "notes://week/42";
    let (answer, result) = harness.owner.defer("week-1");
    assert!(
        harness
            .read(read(uri))
            .await
            .unwrap()
            .starts_with("Approval pending (week-1)")
    );
    assert!(connector.link(0).reads().is_empty());
    harness.owner.answer(Approval::AlreadyPending {
        id: "week-1".into(),
    });
    assert!(
        harness
            .read(read(uri))
            .await
            .unwrap()
            .contains("already pending")
    );
    assert!(reads(&harness).await.is_empty());

    answer.send(DeferredDecision::Allow).unwrap();
    assert_eq!(result.await.unwrap().output, "week 42");

    let (answer, result) = harness.owner.defer("week-2");
    harness.read(read(uri)).await.unwrap();
    answer
        .send(DeferredDecision::Deny(Some("skip this week".into())))
        .unwrap();
    let denied = result.await.unwrap();
    assert!(!denied.approved && denied.is_error);
    assert_eq!(denied.owner_note.as_deref(), Some("skip this week"));

    let (answer, result) = harness.owner.defer("week-3");
    harness.read(read(uri)).await.unwrap();
    drop(answer);
    assert!(result.await.is_err());
    assert_eq!(connector.link(0).reads(), [uri]);

    for (id, uri, expected) in [
        ("week-4", uri, "week 42"),
        ("other-1", "notes://other/x", "other"),
    ] {
        let (answer, result) = harness.owner.defer(id);
        harness.read(read(uri)).await.unwrap();
        answer.send(DeferredDecision::AllowAlways).unwrap();
        let result = result.await.unwrap();
        assert!(result.approved && !result.is_error);
        assert_eq!(result.output, expected);
    }
    let events = reads(&harness).await;
    assert_eq!(
        events
            .iter()
            .map(|event| event["approval"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "owner",
            "denied",
            "cancelled",
            "owner_always",
            "owner_always"
        ],
    );
    assert_eq!(events[2]["is_error"], true);
    assert_eq!(events[3]["template"], WEEK);
    assert!(events[4]["template"].is_null());
    harness.mcp.shutdown().await;

    let reopened = harness.reopen(vec![server("notes")], connector);
    assert_eq!(
        reopened.read(read("notes://week/43")).await.unwrap(),
        "week 43"
    );
    assert_eq!(
        reopened.read(read("notes://other/x")).await.unwrap(),
        "other"
    );
    assert!(reopened.owner.asked().is_empty());
}

#[tokio::test]
async fn resource_ask_globs_allow_only_once_even_for_a_site_enabled_server() {
    let (harness, _) = notes_with(
        |config| {
            config.sites = true;
            config.policy.ask = vec!["resource:notes://week/*".into()];
        },
        |_| {},
    );
    let uri = "notes://week/42";
    let (answer, receipt) = harness.owner.defer("ask-resource");
    harness.read(read(uri)).await.unwrap();
    answer.send(DeferredDecision::AllowAlways).unwrap();
    assert_eq!(receipt.await.unwrap().output, "week 42");
    let request = &harness.owner.requests()[0];
    assert!(!request.sites && !request.can_remember);
    assert_eq!(reads(&harness).await[0]["approval"], "owner");
    assert!(!harness.dir.path("approvals.json").exists());
    assert!(harness.read(read(uri)).await.is_err());
}

#[tokio::test]
async fn site_enabled_servers_still_save_and_reuse_resource_approvals() {
    let (harness, _) = notes_with(|config| config.sites = true, |_| {});
    harness.owner.answer(Approval::AllowAlways);
    assert_eq!(
        harness.read(read("notes://week/42")).await.unwrap(),
        "week 42"
    );
    assert_eq!(
        harness.mcp.status().approvals,
        ["notes@notes://week/{week}"]
    );
    assert_eq!(
        harness.read(read("notes://week/43")).await.unwrap(),
        "week 43"
    );
    let requests = harness.owner.requests();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].sites && requests[0].can_remember);
    let events = reads(&harness).await;
    assert_eq!(events[0]["approval"], "owner_always");
    assert_eq!(events[1]["approval"], "always");
}
