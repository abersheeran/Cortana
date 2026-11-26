use std::{
    collections::BTreeMap, ffi::OsString, fs, io::Write as _, path::Path, slice, sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use cortana_core::{
    AssistantMessage, BoxError, EntryKind, JsonlTapeStore, Message, RunContext, Tape, TapeEntry,
    TapeStore, ToolContext,
};
use cortana_live::Outbox;
use cortana_store_sqlite::SqliteTapeStore;
use serde_json::{Value, json};
use tokio::{sync::mpsc, time};

use super::{Script, Temp, call};
use crate::{CLI_TAPE, app::App, transcripts::open};

fn legacy_store(dir: &Temp) -> Arc<JsonlTapeStore> {
    Arc::new(JsonlTapeStore::new(dir.0.join("tapes")).unwrap())
}

async fn user(store: &dyn TapeStore, tape: &str, text: &str) -> TapeEntry {
    store
        .append(
            tape,
            EntryKind::Message(Message::User(text.into())),
            Value::Null,
        )
        .await
        .unwrap()
}

fn files(dir: &Path) -> BTreeMap<OsString, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (entry.file_name(), fs::read(entry.path()).unwrap())
        })
        .collect()
}

#[tokio::test]
async fn startup_imports_legacy_tapes_and_archives_source_bytes() {
    let dir = Temp::new();
    let legacy = legacy_store(&dir);
    let chat = user(&*legacy, CLI_TAPE, "Earlier conversation").await;
    let telegram = user(&*legacy, "telegram:123456789", "Earlier Telegram turn").await;
    let dream = Tape::new("cortana:dream", legacy);
    let summary = dream.event("run", json!({"status": "ok"})).await.unwrap();
    let source = dir.0.join("tapes");
    fs::OpenOptions::new()
        .append(true)
        .open(source.join("tape-636c69.jsonl"))
        .unwrap()
        .write_all(b"{\"partial\":\xff")
        .unwrap();
    fs::write(source.join(".DS_Store"), b"ignored").unwrap();
    let before = files(&source);
    let archive = dir.0.join("tapes.imported");

    let sqlite = open(&dir.0).await.unwrap();
    assert_eq!(sqlite.read(CLI_TAPE).await.unwrap(), slice::from_ref(&chat));
    assert_eq!(sqlite.read("telegram:123456789").await.unwrap(), [telegram]);
    assert_eq!(sqlite.read("cortana:dream").await.unwrap(), [summary]);
    assert!(!source.exists());
    assert_eq!(files(&archive), before);
    drop(sqlite);

    let reopened = open(&dir.0).await.unwrap();
    assert_eq!(reopened.read(CLI_TAPE).await.unwrap(), [chat]);
    assert!(!source.exists());
    assert_eq!(files(&archive), before);
    assert!(archive_names(&dir).eq([OsString::from("tapes.imported")]));
}

fn archive_names(dir: &Temp) -> impl Iterator<Item = OsString> {
    fs::read_dir(&dir.0).unwrap().filter_map(|entry| {
        let name = entry.unwrap().file_name();
        name.to_str()
            .filter(|name| name.starts_with("tapes.imported"))?;
        Some(name)
    })
}

#[tokio::test]
async fn fresh_start_creates_the_database_without_a_legacy_directory() {
    let dir = Temp::new();
    let data = dir.0.join("nested/data");
    let sqlite = open(&data).await.unwrap();
    let entry = user(&sqlite, CLI_TAPE, "First turn").await;
    assert_eq!(entry.id, 1);
    assert!(data.join("transcripts.db").is_file());
    assert!(!data.join("tapes").exists());
    assert!(!data.join("tapes.imported").exists());
}

#[tokio::test]
async fn startup_uses_a_timestamp_suffix_when_the_archive_exists() {
    let dir = Temp::new();
    let legacy = legacy_store(&dir);
    let entry = user(&*legacy, CLI_TAPE, "Keep both directories").await;
    let source = dir.0.join("tapes");
    let before = files(&source);
    let archive = dir.0.join("tapes.imported");
    fs::create_dir(&archive).unwrap();

    let sqlite = open(&dir.0).await.unwrap();
    assert_eq!(sqlite.read(CLI_TAPE).await.unwrap(), [entry]);
    assert!(!source.exists());
    assert!(files(&archive).is_empty());
    let suffixed: Vec<_> = archive_names(&dir)
        .filter(|name| name != "tapes.imported")
        .collect();
    let [name] = suffixed.as_slice() else {
        panic!("expected one suffixed archive")
    };
    let (timestamp, _) = name
        .to_str()
        .unwrap()
        .strip_prefix("tapes.imported-")
        .unwrap()
        .split_once('-')
        .unwrap();
    assert!(timestamp.parse::<u128>().is_ok());
    assert_eq!(files(&dir.0.join(name)), before);
}

#[tokio::test]
async fn startup_archives_an_import_that_committed_before_a_crash() {
    let dir = Temp::new();
    let legacy = legacy_store(&dir);
    let chat = user(&*legacy, CLI_TAPE, "Imported before the crash").await;
    let dream = user(&*legacy, "cortana:dream", "Imported before the crash too").await;
    let source = dir.0.join("tapes");
    let database = dir.0.join("transcripts.db");
    let sqlite = SqliteTapeStore::open(&database).unwrap();
    let report = sqlite.import_jsonl(&source).await.unwrap();
    assert_eq!((report.tapes_inserted, report.entries_imported), (2, 2));
    drop(sqlite);
    let original_database = fs::read(&database).unwrap();
    let original_source = files(&source);

    let reopened = open(&dir.0).await.unwrap();
    assert_eq!(reopened.read(CLI_TAPE).await.unwrap(), [chat]);
    assert_eq!(reopened.read("cortana:dream").await.unwrap(), [dream]);
    drop(reopened);
    assert!(!source.exists());
    assert_eq!(files(&dir.0.join("tapes.imported")), original_source);
    assert!(fs::read(database).unwrap() == original_database);
}

#[tokio::test]
async fn concurrent_starts_archive_legacy_tapes_once() {
    let dir = Temp::new();
    let legacy = legacy_store(&dir);
    let entry = user(&*legacy, CLI_TAPE, "Import once").await;
    let source = dir.0.join("tapes");
    let before = files(&source);

    let (first, second) = tokio::join!(open(&dir.0), open(&dir.0));
    assert_eq!(
        first.unwrap().read(CLI_TAPE).await.unwrap(),
        slice::from_ref(&entry)
    );
    assert_eq!(second.unwrap().read(CLI_TAPE).await.unwrap(), [entry]);
    assert!(!source.exists());
    assert_eq!(files(&dir.0.join("tapes.imported")), before);
    assert!(archive_names(&dir).eq([OsString::from("tapes.imported")]));
}

async fn assert_migration_error(dir: &Temp, reasons: &[&str]) {
    let source = dir.0.join("tapes");
    let database = dir.0.join("transcripts.db");
    let original_source = files(&source);
    let original_database = fs::read(&database).unwrap();

    let error = open(&dir.0).await.err().unwrap().to_string();
    assert!(error.contains("Could not import legacy tapes"), "{error}");
    for reason in reasons {
        assert!(error.contains(reason), "{error}");
    }
    assert_eq!(files(&source), original_source);
    assert!(fs::read(database).unwrap() == original_database);
    assert_eq!(archive_names(dir).count(), 0);
}

#[tokio::test]
async fn startup_rejects_a_diverged_tape_without_changing_either_store() {
    let dir = Temp::new();
    let sqlite = open(&dir.0).await.unwrap();
    user(&sqlite, CLI_TAPE, "Current record").await;
    drop(sqlite);
    let legacy = legacy_store(&dir);
    user(&*legacy, CLI_TAPE, "Diverged record").await;
    user(&*legacy, "cortana:dream", "Would otherwise import").await;

    assert_migration_error(&dir, &["diverges", "\"cli\""]).await;
}

#[tokio::test]
async fn startup_rejects_unknown_files_without_changing_either_store() {
    let dir = Temp::new();
    drop(open(&dir.0).await.unwrap());
    let legacy = legacy_store(&dir);
    user(&*legacy, CLI_TAPE, "Valid record").await;
    fs::write(dir.0.join("tapes/unexpected.txt"), b"keep me").unwrap();

    assert_migration_error(&dir, &["unexpected.txt"]).await;
}

#[tokio::test]
async fn startup_rejects_a_bad_middle_line_without_changing_either_store() {
    let dir = Temp::new();
    drop(open(&dir.0).await.unwrap());
    let legacy = legacy_store(&dir);
    let first = user(&*legacy, CLI_TAPE, "First").await;
    let last = user(&*legacy, CLI_TAPE, "Last").await;
    let first = serde_json::to_string(&first).unwrap();
    let last = serde_json::to_string(&last).unwrap();
    fs::write(
        dir.0.join("tapes/tape-636c69.jsonl"),
        format!("{first}\nbad\n{last}\n"),
    )
    .unwrap();

    assert_migration_error(&dir, &["line 2", "\"cli\""]).await;
}

async fn legacy_task(dir: &Temp) -> Tape {
    let script = Arc::new(Script::default());
    let app = dir.app(script.clone(), script, legacy_store(dir));
    let args = json!({"prompt": "Finish the work"});
    let context = ToolContext {
        run: RunContext {
            run_id: "fixture".into(),
            tape: app.agent.tape(CLI_TAPE),
            state: Arc::default(),
            step: 1,
        },
        call: call("task_create", args.clone()),
    };
    let create = app
        .live
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == "task_create")
        .unwrap();
    create.call(&context, args).await.unwrap();
    let task = app.agent.tape("cortana:task:1");
    task.handoff("task", Value::Null).await.unwrap();
    task.append(
        EntryKind::Message(Message::User("Finish the work".into())),
        Value::Null,
    )
    .await
    .unwrap();
    task
}

struct TaskOutbox(mpsc::UnboundedSender<String>);

#[async_trait]
impl Outbox for TaskOutbox {
    fn accepts(&self, tape: &str) -> bool {
        tape == CLI_TAPE
    }

    async fn send(&self, tape: &str, _: &str, text: &str) -> Result<(), BoxError> {
        assert_eq!(tape, CLI_TAPE);
        self.0.send(text.into()).unwrap();
        Ok(())
    }
}

async fn run_until_task_delivered(app: &App, dir: &Temp) -> String {
    let (sender, mut replies) = mpsc::unbounded_channel();
    let runner = tokio::spawn(
        app.live
            .clone()
            .run(app.agent.clone(), Arc::new(TaskOutbox(sender))),
    );
    let reply = time::timeout(Duration::from_secs(5), async {
        let reply = replies.recv().await.unwrap();
        let tasks = dir.0.join("tasks.json");
        loop {
            let persisted: Value = serde_json::from_slice(&fs::read(&tasks).unwrap()).unwrap();
            if persisted["tasks"] == json!([]) {
                break reply;
            }
            time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    runner.abort();
    assert!(runner.await.unwrap_err().is_cancelled());
    assert!(replies.try_recv().is_err());
    reply.unwrap()
}

#[tokio::test]
async fn live_resumes_an_interrupted_task_from_its_migrated_tool_history() {
    let dir = Temp::new();
    let task = legacy_task(&dir).await;
    let tool = call("work", json!({"checkpoint": "offline"}));
    task.append(
        EntryKind::Message(Message::Assistant(AssistantMessage {
            content: "Already planned the work".into(),
            tool_calls: vec![tool.clone()],
            ..Default::default()
        })),
        Value::Null,
    )
    .await
    .unwrap();
    let original = task.entries().await.unwrap();
    let sqlite = Arc::new(open(&dir.0).await.unwrap());
    assert_eq!(sqlite.read(task.name()).await.unwrap(), original);
    let script = Arc::new(Script {
        reply: Some(Ok("Resumed")),
        ..Default::default()
    });
    let app = dir.app(script.clone(), script.clone(), sqlite);

    assert_eq!(
        run_until_task_delivered(&app, &dir).await,
        "[Task #1] Resumed"
    );
    let requests = script.requests.lock().unwrap();
    let [request] = requests.as_slice() else {
        panic!("expected one resumed model request")
    };
    let [
        Message::User(prompt),
        Message::Assistant(earlier),
        Message::Tool(interrupted),
        Message::User(note),
    ] = request.messages.as_slice()
    else {
        panic!("expected the tool history and restart note")
    };
    assert_eq!(prompt, "Finish the work");
    assert_eq!(earlier.content, "Already planned the work");
    assert_eq!(earlier.tool_calls, slice::from_ref(&tool));
    assert_eq!(interrupted.call_id, tool.id);
    assert!(interrupted.is_error);
    assert_eq!(
        interrupted.content,
        "tool call interrupted: no result recorded"
    );
    assert!(
        note.starts_with("[Cortana restarted at ")
            && note.contains("after this task (#1) was interrupted.")
    );
}

#[tokio::test]
async fn live_delivers_a_migrated_pending_reply_without_running_the_model() {
    let dir = Temp::new();
    let task = legacy_task(&dir).await;
    task.event("run", json!({"status": "ok"})).await.unwrap();
    let reply = "[Task #1] Already finished";
    task.event("task_reply", json!(reply)).await.unwrap();
    let original = task.entries().await.unwrap();
    let sqlite = Arc::new(open(&dir.0).await.unwrap());
    let script = Arc::new(Script::default());
    let app = dir.app(script.clone(), script.clone(), sqlite);

    assert_eq!(run_until_task_delivered(&app, &dir).await, reply);
    assert!(script.requests.lock().unwrap().is_empty());
    let entries = app.agent.tape(task.name()).entries().await.unwrap();
    assert_eq!(&entries[..original.len()], original);
    assert_eq!(entries.len(), original.len() + 1);
    assert_eq!(
        entries.last().unwrap().kind,
        EntryKind::Event {
            name: "task_delivered".into(),
            data: Value::Null,
        }
    );
    let origin = app.agent.tape(CLI_TAPE).entries().await.unwrap();
    assert!(
        matches!(origin.as_slice(), [TapeEntry {kind: EntryKind::Message(Message::Assistant(message)), ..}]
        if message.content == reply)
    );
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "Requires the sqlite3 shell"]
async fn readme_downgrade_script_round_trips_through_the_jsonl_reader() {
    let dir = Temp::new();
    let sqlite = open(&dir.0).await.unwrap();
    user(&sqlite, CLI_TAPE, "Multi-line\n你好").await;
    sqlite
        .append(
            CLI_TAPE,
            EntryKind::Message(Message::Assistant(AssistantMessage {
                content: "With a tool call".into(),
                tool_calls: vec![call("work", json!({"input": [1, "你好"]}))],
                provider_data: Some(Value::Null),
            })),
            json!({"run_id": "fixture", "nested": {"ok": true}}),
        )
        .await
        .unwrap();
    let other_tape = "cortana:dream/思考's";
    sqlite
        .append(
            other_tape,
            EntryKind::Anchor {
                name: "dream".into(),
                state: json!({"start": 1}),
            },
            Value::Null,
        )
        .await
        .unwrap();
    sqlite
        .append(
            other_tape,
            EntryKind::Event {
                name: "run".into(),
                data: json!({"status": "ok"}),
            },
            Value::Null,
        )
        .await
        .unwrap();

    let expected = [
        (CLI_TAPE, sqlite.read(CLI_TAPE).await.unwrap()),
        (other_tape, sqlite.read(other_tape).await.unwrap()),
    ];
    drop(sqlite);
    let readme = include_str!("../README.md");
    let (_, section) = readme
        .split_once("### Downgrade to the JSONL store\n")
        .unwrap();
    let (_, snippet) = section.split_once("```sh\n").unwrap();
    let (script, _) = snippet.split_once("\n```").unwrap();
    let destination = dir.0.join("output with spaces");
    let output = std::process::Command::new("/bin/sh")
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .current_dir(&dir.0)
        .args(["-c", script, "export-tapes.sh"])
        .arg(dir.0.join("transcripts.db"))
        .arg(&destination)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let exported = JsonlTapeStore::new(&destination).unwrap();
    for (tape, entries) in expected {
        assert_eq!(exported.read(tape).await.unwrap(), entries);
    }
    assert_eq!(files(&destination).len(), 2);
    let text = fs::read_to_string(destination.join("tape-636c69.jsonl")).unwrap();
    let rows: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(rows[0].get("meta").is_none());
    assert!(rows[0]["payload"].is_object());
    assert_eq!(
        rows[1]["meta"],
        json!({"run_id": "fixture", "nested": {"ok": true}})
    );
    assert_eq!(rows[1]["payload"]["data"]["provider_data"], Value::Null);
}
