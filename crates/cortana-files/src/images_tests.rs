use std::{fs::FileTimes, time::SystemTime};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use cortana_core::{AssistantMessage, Image, Message, ToolResult};

use super::*;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";
const JPEG: &[u8] = b"\xff\xd8\xff_JPEG";
const GIF: &[u8] = b"GIF89a_GIF";
const WEBP: &[u8] = b"RIFF____WEBP";

#[tokio::test]
async fn views_magic_bytes_and_records_private_metadata() {
    let test = Fixture::new();
    fs::create_dir(&test.config.images_dir).unwrap();
    fs::set_permissions(&test.config.images_dir, Permissions::from_mode(0o755)).unwrap();
    let path = test.dir.0.join("example.txt");
    let samples = [
        (PNG, "image/png", "png"),
        (JPEG, "image/jpeg", "jpg"),
        (b"GIF87a_GIF".as_slice(), "image/gif", "gif"),
        (GIF, "image/gif", "gif"),
        (WEBP, "image/webp", "webp"),
    ];
    for (content, mime, _) in samples {
        fs::write(&path, content).unwrap();
        let result = test.read(&path).await.unwrap();
        assert!(result.starts_with(&format!(
            "Path: {}\n[image {mime}, 1 KB, sha256 ",
            path.display()
        )));
        assert_eq!(result.rsplit_once("sha256 ").unwrap().1.len(), 13);
    }
    assert_eq!(
        fs::metadata(&test.config.images_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let events = test.events(crate::images::EVENT).await;
    assert_eq!(events.len(), samples.len());
    for (event, (content, mime, extension)) in events.iter().zip(samples) {
        let file = event["file"].as_str().unwrap();
        assert!(file.ends_with(&format!(".{extension}")));
        let sha256 = event["sha256"].as_str().unwrap();
        assert_eq!(sha256.len(), 64);
        let cached = test.config.images_dir.join(file);
        assert_eq!(
            event,
            &json!({
                "call_id": "call-1", "path": path, "file": file, "mime_type": mime,
                "sha256": sha256, "bytes": content.len(),
            })
        );
        assert_eq!(fs::read(&cached).unwrap(), content);
        assert_eq!(
            fs::metadata(cached).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(
        events[0]["sha256"],
        "4c4b6a3be1314ab86138bef4314dde022e600960d8689a2c8f8631802d20dab6"
    );
}

#[tokio::test]
async fn oversized_or_disabled_images_do_not_create_cache_files() {
    let mut test = Fixture::new();
    let path = test.dir.write("large", PNG);
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(MAX_BYTES as u64 + 1)
        .unwrap();
    assert!(
        test.read(&path)
            .await
            .unwrap()
            .ends_with("[image image/png, 10241 KB — too large to show; limit is 10 MiB]")
    );
    assert!(!test.config.images_dir.exists());
    test.config.max_images = 0;
    let small = test.dir.write("small", GIF);
    assert!(
        test.read(&small)
            .await
            .unwrap()
            .ends_with("[image image/gif, 1 KB — image attachments disabled]")
    );
    assert!(!test.config.images_dir.exists());
    assert!(test.events(crate::images::EVENT).await.is_empty());
    assert_eq!(test.events("file").await[1]["kind"], "image");
}

#[tokio::test]
async fn prunes_old_and_excess_regular_files_and_leaves_links_alone() {
    let test = Fixture::new();
    let now = SystemTime::now();
    let oldest = test.dir.write("file-images/old", "old");
    File::open(&oldest)
        .unwrap()
        .set_times(FileTimes::new().set_modified(now - Duration::from_secs(25 * 60 * 60)))
        .unwrap();
    let outside = test.dir.write("outside", "untouched");
    let link = test.config.images_dir.join("link");
    symlink(&outside, &link).unwrap();
    fs::create_dir(test.config.images_dir.join("subdir")).unwrap();
    for index in 0..102u64 {
        let path = test
            .dir
            .write(&format!("file-images/recent-{index:03}"), "");
        File::open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(now - Duration::from_secs(1_000 - index)))
            .unwrap();
    }
    let file = test.dir.write("source", PNG);
    test.read(&file).await.unwrap();
    assert!(!oldest.exists());
    for index in 0..3 {
        assert!(
            !test
                .config
                .images_dir
                .join(format!("recent-{index:03}"))
                .exists()
        );
    }
    assert!(test.config.images_dir.join("recent-003").exists());
    assert!(test.config.images_dir.join("subdir").is_dir());
    assert_eq!(fs::read_link(&link).unwrap(), outside);
    assert_eq!(
        fs::read_dir(&test.config.images_dir)
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().file_type().unwrap().is_file())
            .count(),
        100
    );
    let image_file = test.events(crate::images::EVENT).await.remove(0)["file"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(test.config.images_dir.join(image_file).is_file());
}

async fn turn(test: &Fixture, id: &str, name: &str, path: &Path) -> Message {
    let args = json!({"path": path});
    test.tape
        .append(
            EntryKind::Message(Message::Assistant(AssistantMessage {
                tool_calls: vec![ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments: args.clone(),
                }],
                ..Default::default()
            })),
            Value::Null,
        )
        .await
        .unwrap();
    let content = if name == "file_read" {
        invoke(&test.files(), &test.tape, name, id, args)
            .await
            .unwrap()
    } else {
        "other tool result".into()
    };
    let message = Message::Tool(ToolResult {
        call_id: id.into(),
        name: name.into(),
        content,
        is_error: false,
        images: Vec::new(),
    });
    test.tape
        .append(EntryKind::Message(message.clone()), Value::Null)
        .await
        .unwrap();
    message
}

async fn attached(test: &Fixture, messages: Vec<Message>) -> Vec<Vec<Image>> {
    let mut request = LlmRequest {
        system: String::new(),
        messages,
        user_images: Default::default(),
        tools: Vec::new(),
        disable_tool_calls: false,
    };
    test.files()
        .hook()
        .before_llm_call(&run_context(&test.tape), &mut request)
        .await
        .unwrap();
    request
        .messages
        .into_iter()
        .filter_map(|message| match message {
            Message::Tool(result) => Some(result.images),
            _ => None,
        })
        .collect()
}

fn image(mime: &str, bytes: &[u8]) -> Image {
    Image {
        mime_type: mime.into(),
        data: STANDARD.encode(bytes),
    }
}

#[tokio::test]
async fn attaches_only_recent_images_with_reused_ids_and_respects_anchors() {
    let mut test = Fixture::new();
    test.config.max_images = 2;
    let mut messages = Vec::new();
    for (name, bytes) in [("png", PNG), ("jpg", JPEG), ("gif", GIF), ("webp", WEBP)] {
        let path = test.dir.write(name, bytes);
        messages.push(turn(&test, "call_0", "file_read", &path).await);
        if name == "gif" {
            messages.push(turn(&test, "call_0", "other_tool", &path).await);
        }
    }
    assert_eq!(
        attached(&test, messages.clone()).await,
        [
            vec![],
            vec![],
            vec![image("image/gif", GIF)],
            vec![],
            vec![image("image/webp", WEBP)],
        ]
    );
    test.config.max_images = 0;
    assert!(
        attached(&test, messages.clone())
            .await
            .iter()
            .all(Vec::is_empty)
    );
    test.config.max_images = 3;
    test.tape.handoff("checkpoint", Value::Null).await.unwrap();
    let before = messages.len();
    let after = test.dir.write("after", PNG);
    messages.push(turn(&test, "call_0", "file_read", &after).await);
    let images = attached(&test, messages).await;
    assert!(images[..before].iter().all(Vec::is_empty));
    assert_eq!(images[before], [image("image/png", PNG)]);
}

#[tokio::test]
async fn skips_unsafe_or_missing_cached_images_and_refills_the_limit() {
    let mut test = Fixture::new();
    test.config.max_images = 1;
    let good = test.dir.write("first", PNG);
    let bad = test.dir.write("second", JPEG);
    let gone = test.dir.write("third", WEBP);
    let messages = vec![
        turn(&test, "first", "file_read", &good).await,
        turn(&test, "second", "file_read", &bad).await,
        turn(&test, "third", "file_read", &gone).await,
    ];
    let events = test.events(crate::images::EVENT).await;
    let replaced = test
        .config
        .images_dir
        .join(events[1]["file"].as_str().unwrap());
    fs::remove_file(&replaced).unwrap();
    symlink(&bad, &replaced).unwrap();
    fs::remove_file(
        test.config
            .images_dir
            .join(events[2]["file"].as_str().unwrap()),
    )
    .unwrap();
    test.tape
        .event(
            crate::images::EVENT,
            json!({
                "call_id": "third", "file": "../third", "mime_type": "image/webp",
            }),
        )
        .await
        .unwrap();
    let result = attached(&test, messages.clone()).await;
    assert_eq!(result, [vec![image("image/png", PNG)], vec![], vec![]]);

    let real = test.dir.0.join("moved");
    fs::rename(&test.config.images_dir, &real).unwrap();
    symlink(&real, &test.config.images_dir).unwrap();
    assert!(attached(&test, messages).await.iter().all(Vec::is_empty));
    assert!(test.read(&good).await.is_err());
}

#[tokio::test]
async fn coalesced_approval_images_attach_to_the_user_update_with_the_recent_limit() {
    let mut test = Fixture::new();
    let inputs = [("png", PNG), ("gif", GIF), ("jpeg", JPEG)];
    for (name, bytes) in inputs {
        test.read(&test.dir.write(name, bytes)).await.unwrap();
    }
    let images = test.events(crate::images::EVENT).await;
    let text = "[Approval update: first]\n\n[Approval update: second]";
    test.tape.event(crate::images::EVENT, json!({
        "call_id":"pending", "file":images[2]["file"], "mime_type":"image/jpeg", "approval_id":"second",
    })).await.unwrap();
    test.tape.append(EntryKind::Message(Message::User(text.into())), json!({
        "source":"approval", "approval_id":"first", "approval_ids":["first","second"], "file_images":images,
    })).await.unwrap();
    test.config.max_images = 2;
    let pending = Message::Tool(ToolResult {
        call_id: "pending".into(),
        name: "file_read".into(),
        content: "Approval pending".into(),
        is_error: false,
        images: Vec::new(),
    });
    let mut request = LlmRequest {
        messages: vec![pending.clone(), Message::User(text.into())],
        ..Default::default()
    };
    test.files()
        .hook()
        .before_llm_call(&run_context(&test.tape), &mut request)
        .await
        .unwrap();
    assert_eq!(request.messages[0], pending);
    assert_eq!(
        request.user_images[&1],
        [image("image/gif", GIF), image("image/jpeg", JPEG)]
    );
}
