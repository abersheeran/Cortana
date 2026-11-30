use std::{
    fs::{self, File},
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use cortana_core::{
    BoxError, EntryKind, Image, LlmRequest, Message, RunContext, Tape, TapeEntry, TapeStore,
    ToolCall, ToolContext, ToolResult,
};
use rmcp::model::{CallToolResult, ContentBlock};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{DecodeError, EVENT, MAX_AGE, MAX_FILES, MAX_IMAGE_BYTES, decode};
use crate::{
    Mcp, McpConfig, ServerConfig,
    testing::{FakeConnector, Harness, server},
};

// One-pixel images.
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGM4IScHAAK2AQU0pnWqAAAAAElFTkSuQmCC";
const JPEG: &str = concat!(
    "/9j//gAPTGF2YzYzLjEuMTAxAP/bAEMACAQEBAQEBQUFBQUFBgYGBgYGBgYGBgcHBwgICAcHBwYGBwcICAgICQkJCAgICAkJCgoKDAwLCw4ODhERF",
    "P/EAE0AAQEAAAAAAAAAAAAAAAAAAAAGAQEBAQAAAAAAAAAAAAAAAAAABQcQAQAAAAAAAAAAAAAAAAAAAAARAQAAAAAAAAAAAAAAAAAAAAD/wAARCAABAAEDARIAAhIAAxIA/9oADAMBAAIRAxEAPwCQEIaqP//Z",
);
const WEBP: &str = "UklGRh4AAABXRUJQVlA4TBEAAAAvAAAAAAdQjyLXo/+BiOh/AAA=";
const GIF: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";

fn camera() -> ServerConfig {
    let mut config = server("camera");
    config.policy.allow = vec!["capture".to_owned(), "pinned".to_owned()];
    config
}

fn harness(result: CallToolResult, max_images: usize) -> Harness {
    let connector = FakeConnector::new(&["capture"]);
    connector.offer(|offer| {
        offer.results.insert("capture".into(), result);
    });
    Harness::with_config(vec![camera()], connector, |config| {
        config.max_images = max_images
    })
}

async fn invoke(harness: &Harness, id: &str, name: &str, args: Value) -> Result<String, String> {
    let run = &harness.ctx.run;
    let tool = match harness
        .mcp
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == name)
    {
        Some(tool) => tool,
        None => harness
            .mcp
            .tool_source()
            .tools(run)
            .await
            .unwrap()
            .into_iter()
            .find(|tool| tool.spec().name == name)
            .unwrap(),
    };
    let ctx = ToolContext {
        run: run.clone(),
        call: ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: args.clone(),
        },
    };
    tool.call(&ctx, args)
        .await
        .map_err(|error| error.to_string())
}

async fn capture(harness: &Harness, id: &str) -> Result<String, String> {
    invoke(harness, id, "mcp_call", json!({"name": "camera__capture"})).await
}

fn tool_message(id: &str) -> Message {
    Message::Tool(ToolResult {
        call_id: id.to_owned(),
        name: "capture".to_owned(),
        content: "recorded tool result".to_owned(),
        is_error: false,
        images: Vec::new(),
    })
}

async fn attach(mcp: &Mcp, run: &RunContext, messages: Vec<Message>) -> Vec<Vec<Image>> {
    let mut request = LlmRequest {
        system: String::new(),
        messages,
        user_images: Default::default(),
        tools: Vec::new(),
        disable_tool_calls: false,
    };
    assert_eq!(
        mcp.hook().before_llm_call(run, &mut request).await.unwrap(),
        None
    );
    request
        .messages
        .into_iter()
        .filter_map(|message| match message {
            Message::Tool(result) => Some(result.images),
            _ => None,
        })
        .collect()
}

fn image(mime_type: &str, data: &str) -> Image {
    Image {
        mime_type: mime_type.to_owned(),
        data: data.to_owned(),
    }
}

fn saved_file(dir: &Path, record: &Value, mime: &str, ext: &str, data: &str) {
    let bytes = STANDARD.decode(data).unwrap();
    let sha256 = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let file = record["file"].as_str().unwrap();
    let (stamp, rest) = file.split_once('-').unwrap();
    let (seq, suffix) = rest.split_once('-').unwrap();
    assert_eq!(stamp.len(), 13);
    assert!(stamp.bytes().all(|byte| byte.is_ascii_digit()));
    assert!(seq.len() >= 4 && seq.bytes().all(|byte| byte.is_ascii_digit()));
    assert_eq!(suffix, format!("{}.{ext}", &sha256[..12]));
    assert_eq!(
        *record,
        json!({
            "file": file, "sha256": sha256, "bytes": bytes.len(), "mime_type": mime,
        })
    );
    let path = dir.join(file);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(
        fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[tokio::test]
async fn keeps_recent_images_from_gateway_mounted_and_always_loaded_calls() {
    let connector = FakeConnector::new(&["capture", "pinned"]);
    let mut config = camera();
    config.mount = true;
    config.always_load = vec!["pinned".to_owned()];
    let harness = Harness::new(vec![config], connector.clone());
    harness.mcp.preload().await;
    connector.offer(|offer| {
        let mut result = CallToolResult::success(vec![
            ContentBlock::text("First capture"),
            ContentBlock::image(GIF, "image/gif"),
            ContentBlock::image(format!(" {}\n{}\t", &PNG[..32], &PNG[32..]), "IMAGE/PNG"),
            ContentBlock::image(JPEG, " IMAGE/JPG ; quality=80 "),
            ContentBlock::image(WEBP, "image/webp"),
        ]);
        result.structured_content = Some(json!({"duplicate": "ignored when text exists"}));
        offer.results.insert("capture".into(), result);
    });
    let gateway_text = capture(&harness, "gateway").await.unwrap();
    assert!(gateway_text.starts_with("First capture\n[image image/gif, 1 KB — not shown]"));
    assert!(gateway_text.contains("Loaded for the current context: camera__capture"));
    assert!(!gateway_text.contains("duplicate"));
    assert_eq!(gateway_text.matches("sha256 ").count(), 3);

    connector.offer(|offer| {
        let mut result = CallToolResult::success(vec![ContentBlock::image(GIF, "image/gif")]);
        result.structured_content = Some(json!({"width": 1}));
        offer.results.insert("capture".into(), result);
        offer.results.insert(
            "pinned".into(),
            CallToolResult::success(vec![
                ContentBlock::image(JPEG, "image/jpeg"),
                ContentBlock::image(PNG, "image/png"),
            ]),
        );
    });
    let mounted_text = invoke(&harness, "mounted", "camera__capture", json!({}))
        .await
        .unwrap();
    assert!(mounted_text.starts_with("[image image/gif, 1 KB, sha256 "));
    assert!(mounted_text.ends_with("\n{\"width\":1}"));
    let pinned_text = invoke(&harness, "pinned", "camera__pinned", json!({}))
        .await
        .unwrap();
    assert_eq!(pinned_text.matches("sha256 ").count(), 2);

    let dir = harness.dir.path("mcp-images");
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let events = harness.events(EVENT).await;
    assert_eq!(events.len(), 3);
    for (event, (id, name, count)) in events.iter().zip([
        ("gateway", "capture", 3),
        ("mounted", "capture", 1),
        ("pinned", "pinned", 2),
    ]) {
        assert_eq!(event["call_id"], id);
        assert_eq!(event["server"], "camera");
        assert_eq!(event["tool"], name);
        assert_eq!(event["images"].as_array().unwrap().len(), count);
    }
    let first = &events[0]["images"];
    let last = &events[2]["images"];
    for (record, mime, ext, data) in [
        (&first[0], "image/png", "png", PNG),
        (&first[1], "image/jpeg", "jpg", JPEG),
        (&first[2], "image/webp", "webp", WEBP),
        (&events[1]["images"][0], "image/gif", "gif", GIF),
        (&last[0], "image/jpeg", "jpg", JPEG),
        (&last[1], "image/png", "png", PNG),
    ] {
        saved_file(&dir, record, mime, ext, data);
    }
    assert_ne!(first[1]["file"], last[0]["file"]);
    assert_eq!(first[1]["sha256"], last[0]["sha256"]);
    assert_eq!(fs::read_dir(dir).unwrap().count(), 6);
    assert_eq!(
        attach(
            &harness.mcp,
            &harness.ctx.run,
            vec![
                tool_message("gateway"),
                tool_message("mounted"),
                tool_message("pinned"),
            ]
        )
        .await,
        [
            vec![],
            vec![image("image/gif", GIF)],
            vec![image("image/jpeg", JPEG), image("image/png", PNG)],
        ]
    );
}

#[derive(Default)]
struct UnreadableTape(AtomicUsize);

#[async_trait]
impl TapeStore for UnreadableTape {
    async fn append(&self, _: &str, _: EntryKind, _: Value) -> Result<TapeEntry, BoxError> {
        panic!("hydration should never write to the tape");
    }

    async fn read(&self, _: &str) -> Result<Vec<TapeEntry>, BoxError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        Err("unreadable test tape".into())
    }
}

#[tokio::test]
async fn disabled_images_keep_legacy_text_and_fast_paths_skip_the_tape() {
    let result = CallToolResult::success(vec![ContentBlock::image(PNG, "IMAGE/PNG")]);
    let disabled = harness(result.clone(), 0);
    assert_eq!(
        capture(&disabled, "legacy").await.unwrap(),
        "[image IMAGE/PNG, 1 KB — not shown]"
    );
    assert!(!disabled.dir.path("mcp-images").exists());
    assert!(disabled.events(EVENT).await.is_empty());

    let store = Arc::new(UnreadableTape::default());
    let run = RunContext {
        tape: Tape::new("unreadable", store.clone()),
        ..disabled.ctx.run.clone()
    };
    assert!(attach(&disabled.mcp, &run, vec![tool_message("legacy")]).await[0].is_empty());

    let enabled = harness(result, 3);
    assert!(
        attach(&enabled.mcp, &run, vec![Message::User("hello".into())])
            .await
            .is_empty()
    );
    assert_eq!(store.0.load(Ordering::Relaxed), 0);
    // With a tool message and images enabled, a read failure still leaves the request usable.
    assert!(attach(&enabled.mcp, &run, vec![tool_message("legacy")]).await[0].is_empty());
    assert_eq!(store.0.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn rejects_bad_image_blocks_and_attaches_a_screenshot_from_an_error() {
    let oversized = STANDARD.encode(vec![0; MAX_IMAGE_BYTES + 1]);
    let harness = harness(
        CallToolResult::error(vec![
            ContentBlock::text("Capture failed"),
            ContentBlock::image(PNG, "image/svg+xml"),
            ContentBlock::image("not base64!", "image/jpeg"),
            ContentBlock::image(" \t\r\n", "image/webp"),
            ContentBlock::image(oversized, "image/gif"),
            ContentBlock::audio("YQ==", "audio/wav"),
            ContentBlock::image(PNG, "image/png"),
        ]),
        1,
    );
    let error = capture(&harness, "error").await.unwrap_err();
    assert!(
        error.starts_with(concat!(
            "Capture failed\n",
            "[image image/svg+xml, 1 KB — not shown]\n",
            "[image image/jpeg — invalid data]\n",
            "[image image/webp — invalid data]\n",
            "[image image/gif, 10241 KB — too large to show]\n",
            "[audio audio/wav, 1 KB — not shown]\n",
            "[image image/png, 1 KB, sha256 ",
        )),
        "{error}"
    );
    assert_eq!(
        harness.events(EVENT).await[0]["images"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(harness.events("mcp_call").await[0]["is_error"], true);
    let mut message = tool_message("error");
    if let Message::Tool(result) = &mut message {
        result.is_error = true;
    }
    assert_eq!(
        attach(&harness.mcp, &harness.ctx.run, vec![message]).await,
        [vec![image("image/png", PNG)]]
    );
}

#[test]
fn decode_accepts_the_exact_decoded_limit() {
    let encoded = STANDARD.encode(vec![42; MAX_IMAGE_BYTES]);
    assert!(matches!(decode(&encoded), Ok(bytes) if bytes.len() == MAX_IMAGE_BYTES));
    assert!(matches!(decode("AA=A"), Err(DecodeError::Invalid)));
}

#[tokio::test]
async fn a_fresh_gateway_hydrates_only_events_after_the_last_anchor() {
    let connector = FakeConnector::new(&["capture"]);
    connector.offer(|offer| {
        offer.results.insert(
            "capture".into(),
            CallToolResult::success(vec![ContentBlock::image(PNG, "image/png")]),
        );
    });
    let harness = Harness::new(vec![camera()], connector.clone());
    let run = harness.ctx.run.clone();
    run.tape.handoff("first", Value::Null).await.unwrap();
    capture(&harness, "old").await.unwrap();
    run.tape.handoff("second", Value::Null).await.unwrap();
    capture(&harness, "current").await.unwrap();
    let old_events = harness.events(EVENT).await;
    harness.mcp.shutdown().await;
    let restarted = harness.reopen(vec![camera()], connector.clone());
    for event in old_events {
        assert!(
            restarted
                .dir
                .path("mcp-images")
                .join(event["images"][0]["file"].as_str().unwrap())
                .exists()
        );
    }
    // Include an old tool message to test the event boundary independently of LastAnchor.
    assert_eq!(
        attach(
            &restarted.mcp,
            &run,
            vec![tool_message("old"), tool_message("current")]
        )
        .await,
        [vec![], vec![image("image/png", PNG)]]
    );
    assert_eq!(connector.connects(), 1);
}

#[tokio::test]
async fn missing_oversized_and_unsafe_files_leave_room_for_readable_images() {
    let harness = Harness::with_config(
        Vec::new(),
        FakeConnector::new(&[]),
        |config: &mut McpConfig| {
            config.max_images = 2;
        },
    );
    let dir = harness.dir.path("mcp-images");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("old.png"), STANDARD.decode(PNG).unwrap()).unwrap();
    fs::write(dir.join("one.jpg"), STANDARD.decode(JPEG).unwrap()).unwrap();
    fs::write(dir.join("two.webp"), STANDARD.decode(WEBP).unwrap()).unwrap();
    let outside = harness.dir.path("outside.png");
    fs::write(&outside, STANDARD.decode(PNG).unwrap()).unwrap();
    symlink(outside, dir.join("link.png")).unwrap();
    fs::write(dir.join("with\\slash.png"), b"untrusted").unwrap();
    fs::write(dir.join("empty.png"), []).unwrap();
    fs::create_dir(dir.join("directory.png")).unwrap();
    File::create(dir.join("big.png"))
        .unwrap()
        .set_len(MAX_IMAGE_BYTES as u64 + 1)
        .unwrap();
    let run = &harness.ctx.run;
    let records = [
        ("old.png", "image/png"),
        ("one.jpg", "Image/JPG"),
        ("two.webp", "image/webp"),
        ("old.png", "image/svg+xml"),
        ("", "image/png"),
        ("..", "image/png"),
        ("../outside.png", "image/png"),
        ("with\\slash.png", "image/png"),
        ("missing.png", "image/png"),
        ("link.png", "image/png"),
        ("empty.png", "image/png"),
        ("directory.png", "image/png"),
        ("big.png", "image/png"),
    ]
    .map(|(file, mime)| json!({"file":file, "mime_type":mime}));
    run.tape
        .event(EVENT, json!({"call_id":"present", "images":records}))
        .await
        .unwrap();
    run.tape
        .event(
            EVENT,
            json!({
                "call_id":"absent", "images":[{"file":"old.png","mime_type":"image/png"}]
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        attach(&harness.mcp, run, vec![tool_message("present")]).await,
        [vec![image("image/jpeg", JPEG), image("image/webp", WEBP)]]
    );
}

#[tokio::test]
async fn saving_prunes_old_and_excess_regular_files() {
    let harness = harness(
        CallToolResult::success(vec![ContentBlock::image(PNG, "image/png")]),
        3,
    );
    let dir = harness.dir.path("mcp-images");
    fs::create_dir_all(&dir).unwrap();
    let now = SystemTime::now();
    let expired = dir.join("expired");
    File::create(&expired)
        .unwrap()
        .set_modified(now - MAX_AGE - Duration::from_secs(10))
        .unwrap();
    for num in 0..MAX_FILES + 2 {
        File::create(dir.join(format!("existing-{num}")))
            .unwrap()
            .set_modified(now - Duration::from_secs((MAX_FILES + 2 - num) as u64))
            .unwrap();
    }
    fs::create_dir(dir.join("subdir")).unwrap();
    let link = dir.join("link");
    symlink(&expired, &link).unwrap();
    capture(&harness, "prune").await.unwrap();
    assert!(!expired.exists());
    assert!(dir.join("subdir").is_dir());
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    for num in 0..MAX_FILES + 2 {
        assert_eq!(dir.join(format!("existing-{num}")).exists(), num >= 3);
    }
    assert_eq!(
        fs::read_dir(&dir)
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().file_type().unwrap().is_file())
            .count(),
        MAX_FILES
    );
    let events = harness.events(EVENT).await;
    let file = events[0]["images"][0]["file"].as_str().unwrap();
    assert_eq!(
        fs::read(dir.join(file)).unwrap(),
        STANDARD.decode(PNG).unwrap()
    );
}

#[tokio::test]
async fn a_save_failure_leaves_the_tool_result_and_records_no_image() {
    let harness = harness(
        CallToolResult::success(vec![
            ContentBlock::text("Here is the result"),
            ContentBlock::image(PNG, "image/png"),
        ]),
        3,
    );
    fs::write(harness.dir.path("mcp-images"), b"blocks directory creation").unwrap();
    assert_eq!(
        capture(&harness, "blocked").await.unwrap(),
        "Here is the result\n[image image/png, 1 KB — not shown]"
    );
    assert!(harness.events(EVENT).await.is_empty());
}

#[tokio::test]
async fn deferred_mcp_images_attach_to_the_approval_message_and_never_to_the_pending_result() {
    use crate::DeferredDecision;

    let connector = FakeConnector::new(&["capture"]);
    connector.offer(|offer| {
        offer.results.insert(
            "capture".into(),
            CallToolResult::success(vec![
                ContentBlock::image(PNG, "image/png"),
                ContentBlock::image(GIF, "image/gif"),
            ]),
        );
    });
    let fixture = Harness::with_config(vec![server("camera")], connector, |config| {
        config.max_images = 2
    });
    let (answer, result) = fixture.owner.defer("pending-camera");
    assert!(
        capture(&fixture, "camera-call")
            .await
            .unwrap()
            .starts_with("Approval pending")
    );
    answer.send(DeferredDecision::Allow).unwrap();
    assert!(!result.await.unwrap().is_error);

    let events = fixture.events(EVENT).await;
    assert_eq!(events[0]["approval_id"], "pending-camera");
    assert_eq!(events[0]["images"].as_array().unwrap().len(), 2);
    let pending = tool_message("camera-call");
    let mut images = events[0]["images"].as_array().unwrap().clone();
    images.insert(0, images[0].clone());
    let update =
        Message::User("[Approval update: pending-camera]\n\n[Approval update: next]".into());
    fixture
        .ctx
        .run
        .tape
        .append(
            EntryKind::Message(update.clone()),
            json!({
                "source":"approval", "approval_ids":["pending-camera","next"], "mcp_images":images,
            }),
        )
        .await
        .unwrap();
    let mut request = LlmRequest {
        messages: vec![pending.clone(), update],
        ..Default::default()
    };
    fixture
        .mcp
        .hook()
        .before_llm_call(&fixture.ctx.run, &mut request)
        .await
        .unwrap();
    assert_eq!(request.messages[0], pending);
    assert_eq!(
        request.user_images[&1]
            .iter()
            .map(|image| image.data.as_str())
            .collect::<Vec<_>>(),
        [PNG, GIF]
    );
}
