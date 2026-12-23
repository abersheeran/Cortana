use std::{
    fs::{self, File, OpenOptions},
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use cortana_core::{
    AssistantMessage, EntryKind, JsonlTapeStore, Message, Tape, TapeEntry, TapeStore, ToolCall,
    ToolResult,
};
use cortana_store_sqlite::{ImportReport, MOVE_IGNORE_FRAME, SqliteTapeStore};
use rusqlite::{Connection, config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE};
use serde_json::{Value, json};

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new() -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "cortana-store-sqlite-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn database(&self) -> PathBuf {
        self.0.join("test.db")
    }

    fn store(&self) -> SqliteTapeStore {
        SqliteTapeStore::open(self.database()).unwrap()
    }

    fn source_dir(&self) -> PathBuf {
        let dir = self.0.join("tapes");
        fs::create_dir(&dir).unwrap();
        dir
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn user(text: impl Into<String>) -> EntryKind {
    EntryKind::Message(Message::User(text.into()))
}

fn record(id: u64, at: u64, text: &str) -> TapeEntry {
    TapeEntry {
        id,
        at,
        kind: user(text),
        meta: json!({"run_id": "legacy"}),
    }
}

fn write_jsonl(path: &Path, entries: &[TapeEntry]) {
    let mut file = File::create(path).unwrap();
    for entry in entries {
        serde_json::to_writer(&mut file, entry).unwrap();
        writeln!(file).unwrap();
    }
}

#[tokio::test]
async fn checkpoint_flushes_and_truncates_the_wal_while_open() {
    let scratch = ScratchDir::new();
    let store = scratch.store();
    let wal = scratch.database().with_file_name("test.db-wal");
    let entry = store
        .append("log", user("committed"), Value::Null)
        .await
        .unwrap();
    assert!(fs::metadata(&wal).unwrap().len() > 0);

    store.checkpoint().await.unwrap();
    assert_eq!(fs::metadata(wal).unwrap().len(), 0);
    let copy = scratch.0.join("copy.db");
    fs::copy(scratch.database(), &copy).unwrap();
    let copied = SqliteTapeStore::open(copy).unwrap();
    assert_eq!(copied.read("log").await.unwrap(), [entry]);
}

#[tokio::test]
async fn sqlite_round_trips_records_and_continues_ids_in_a_new_instance() {
    let scratch = ScratchDir::new();
    let tape = Tape::new("log", Arc::new(scratch.store()));
    let user = tape
        .append(user("line one\nline two"), Value::Null)
        .await
        .unwrap();
    let assistant = tape
        .append(
            EntryKind::Message(Message::Assistant(AssistantMessage {
                provider_data: Some(json!({"opaque": [1, null]})),
                ..Default::default()
            })),
            json!({"run_id": "1"}),
        )
        .await
        .unwrap();
    let anchor = tape
        .handoff("after", json!({"summary": "two lines"}))
        .await
        .unwrap();
    drop(tape);

    let recovered = Tape::new("log", Arc::new(scratch.store()));
    assert_eq!(
        recovered.entries().await.unwrap(),
        [user.clone(), assistant.clone(), anchor.clone()]
    );
    let event = recovered
        .event("custom", json!({"final": true}))
        .await
        .unwrap();
    assert_eq!([user.id, assistant.id, anchor.id, event.id], [1, 2, 3, 4]);
    assert_eq!(
        recovered.entries().await.unwrap(),
        [user, assistant, anchor, event]
    );
}

#[tokio::test]
async fn different_tape_names_stay_separate() {
    let scratch = ScratchDir::new();
    let store = scratch.store();
    let names = [
        "../escape",
        "..%2Fescape",
        "/absolute",
        "a/b",
        "a%2Fb",
        "case",
        "CASE",
        "é",
        "e\u{301}",
    ];
    for name in names {
        assert_eq!(
            store
                .append(name, user(name), Value::Null)
                .await
                .unwrap()
                .id,
            1
        );
    }
    for name in names {
        let entries = store.read(name).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, user(name));
    }
}

#[tokio::test]
async fn sqlite_appends_are_serialized_across_store_instances() {
    let scratch = ScratchDir::new();
    let first = Arc::new(scratch.store());
    let second = Arc::new(scratch.store());
    let mut appends = tokio::task::JoinSet::new();
    for index in 0..16 {
        let store = Arc::clone(if index % 2 == 0 { &first } else { &second });
        appends.spawn(async move {
            store
                .append("log", user(index.to_string()), Value::Null)
                .await
                .unwrap()
        });
    }
    let mut written = appends.join_all().await;
    written.sort_unstable_by_key(|entry| entry.id);
    assert!(written.iter().map(|entry| entry.id).eq(1..=16));
    assert_eq!(first.read("log").await.unwrap(), written);
    assert_eq!(second.read("log").await.unwrap(), written);
}

#[tokio::test]
async fn missing_tape_reads_empty() {
    let scratch = ScratchDir::new();
    assert!(scratch.store().read("missing").await.unwrap().is_empty());
}

#[tokio::test]
async fn empty_tape_name_errors() {
    let scratch = ScratchDir::new();
    let store = scratch.store();
    assert_eq!(
        store.read("").await.unwrap_err().to_string(),
        "empty tape name"
    );
    assert_eq!(
        store
            .append("", user("empty"), Value::Null)
            .await
            .unwrap_err()
            .to_string(),
        "empty tape name"
    );
}

#[test]
fn initializes_v1_with_a_strict_entries_table_index_and_wal() {
    let scratch = ScratchDir::new();
    let _store = scratch.store();
    let db = Connection::open(scratch.database()).unwrap();
    let version: i64 = db
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    let mode: String = db
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    let strict: bool = db
        .query_row(
            "SELECT strict FROM pragma_table_list WHERE name = 'entries'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let index: String = db
        .query_row(
            "SELECT name FROM pragma_index_info('entries_at')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        (version, mode.as_str(), strict, index.as_str()),
        (1, "wal", true, "at")
    );
}

#[test]
fn concurrent_opens_initialize_the_same_database() {
    for _ in 0..8 {
        let scratch = ScratchDir::new();
        let path = scratch.database();
        let barrier = Barrier::new(2);
        thread::scope(|scope| {
            let open = || {
                barrier.wait();
                SqliteTapeStore::open(&path).unwrap()
            };
            let first = scope.spawn(open);
            let second = scope.spawn(open);
            let (_first, _second) = (first.join().unwrap(), second.join().unwrap());
        });
    }
}

#[test]
fn rejects_future_schema_without_writing() {
    let scratch = ScratchDir::new();
    let path = scratch.database();
    let db = Connection::open(&path).unwrap();
    db.execute_batch("PRAGMA user_version = 2").unwrap();
    drop(db);
    let before = fs::read(&path).unwrap();
    let error = SqliteTapeStore::open(&path).err().unwrap();
    assert!(error.to_string().contains("schema version 2"));
    assert_eq!(fs::read(path).unwrap(), before);
}

#[test]
fn rejects_future_wal_schema_without_checkpointing() {
    let scratch = ScratchDir::new();
    let path = scratch.database();
    let wal = scratch.0.join("test.db-wal");
    let db = Connection::open(&path).unwrap();
    db.set_db_config(SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .unwrap();
    db.execute_batch("PRAGMA journal_mode = WAL; PRAGMA user_version = 2")
        .unwrap();
    drop(db);
    let before = fs::read(&path).unwrap();
    let before_wal = fs::read(&wal).unwrap();

    let error = SqliteTapeStore::open(&path).err().unwrap();
    assert!(error.to_string().contains("schema version 2"));
    assert!(fs::read(path).unwrap() == before, "database bytes changed");
    assert!(fs::read(wal).unwrap() == before_wal, "WAL bytes changed");
}

#[test]
fn rejects_non_empty_unversioned_database_without_writing() {
    let scratch = ScratchDir::new();
    let path = scratch.database();
    let db = Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE foreign_data (id INTEGER PRIMARY KEY)")
        .unwrap();
    drop(db);
    let before = fs::read(&path).unwrap();
    let error = SqliteTapeStore::open(&path).err().unwrap();
    assert!(error.to_string().contains("non-empty"));
    assert_eq!(fs::read(path).unwrap(), before);
}

#[tokio::test]
async fn append_rejects_unreadable_json_without_consuming_an_id() {
    let scratch = ScratchDir::new();
    let store = scratch.store();
    let deep = (0..140).fold(Value::Null, |value, _| Value::Array(vec![value]));
    let anchor = EntryKind::Anchor {
        name: "deep".into(),
        state: deep.clone(),
    };
    for (kind, meta) in [(anchor, Value::Null), (user("deep metadata"), deep)] {
        let error = store.append("log", kind, meta).await.unwrap_err();
        assert!(error.to_string().contains("recursion limit"), "{error}");
    }
    let entry = store
        .append("log", user("valid"), Value::Null)
        .await
        .unwrap();
    assert_eq!(entry.id, 1);
    assert_eq!(store.read("log").await.unwrap(), [entry]);
}

#[tokio::test]
async fn import_inserts_multiple_tapes_in_global_sequence_order() {
    let scratch = ScratchDir::new();
    let dir = scratch.source_dir();
    let store = scratch.store();
    let beta = [
        record(1, 30, "late"),
        record(2, 20, "tie"),
        record(3, 20, "same tape tie"),
    ];
    let early = [record(1, 10, "earliest"), record(2, 20, "other tape tie")];
    write_jsonl(&dir.join("tape-e697a9.jsonl"), &early); // 早
    write_jsonl(&dir.join("tape-62657461.jsonl"), &beta); // beta

    assert_eq!(
        store.import_jsonl(&dir).await.unwrap(),
        ImportReport {
            tapes_inserted: 2,
            entries_imported: 5,
            ..Default::default()
        }
    );
    assert_eq!(store.read("beta").await.unwrap(), beta);
    assert_eq!(store.read("早").await.unwrap(), early);
    let db = Connection::open(scratch.database()).unwrap();
    let mut statement = db
        .prepare("SELECT seq, tape, id FROM entries ORDER BY seq")
        .unwrap();
    let order = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(
        order
            .iter()
            .map(|(seq, tape, id)| (*seq, tape.as_str(), *id))
            .eq([
                (1, "早", 1),
                (2, "beta", 2),
                (3, "beta", 3),
                (4, "早", 2),
                (5, "beta", 1),
            ])
    );
}

#[tokio::test]
async fn import_extends_a_matching_database_prefix() {
    let scratch = ScratchDir::new();
    let dir = scratch.source_dir();
    let path = dir.join("tape-6c6f67.jsonl"); // log
    let store = scratch.store();
    let entries = [record(1, 10, "first"), record(2, 20, "second")];
    write_jsonl(&path, &entries[..1]);
    store.import_jsonl(&dir).await.unwrap();

    write_jsonl(&path, &entries);
    assert_eq!(
        store.import_jsonl(&dir).await.unwrap(),
        ImportReport {
            tapes_extended: 1,
            entries_imported: 1,
            ..Default::default()
        }
    );
    assert_eq!(store.read("log").await.unwrap(), entries);
    assert_eq!(
        store
            .append("log", user("third"), Value::Null)
            .await
            .unwrap()
            .id,
        3
    );
}

#[tokio::test]
async fn import_skips_equal_and_shorter_sources() {
    let scratch = ScratchDir::new();
    let dir = scratch.source_dir();
    let path = dir.join("tape-6c6f67.jsonl"); // log
    let store = scratch.store();
    let entries = [record(1, 10, "first"), record(2, 20, "second")];
    write_jsonl(&path, &entries);
    store.import_jsonl(&dir).await.unwrap();
    write_jsonl(&dir.join("tape-656d707479.jsonl"), &[]); // empty

    for source in [&entries[..], &entries[..1], &entries[..0]] {
        write_jsonl(&path, source);
        assert_eq!(
            store.import_jsonl(&dir).await.unwrap(),
            ImportReport {
                tapes_skipped: 2,
                ..Default::default()
            }
        );
        assert_eq!(store.read("log").await.unwrap(), entries);
        assert!(store.read("empty").await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn import_divergence_leaves_all_tapes_unchanged() {
    let scratch = ScratchDir::new();
    let dir = scratch.source_dir();
    let store = scratch.store();
    let stable_path = dir.join("tape-61.jsonl"); // a
    let diverged_path = dir.join("tape-7a.jsonl"); // z
    let stable = [record(1, 10, "first"), record(2, 20, "second")];
    let original = record(1, 10, "original");
    write_jsonl(&stable_path, &stable[..1]);
    write_jsonl(&diverged_path, std::slice::from_ref(&original));
    store.import_jsonl(&dir).await.unwrap();

    write_jsonl(&stable_path, &stable);
    write_jsonl(&dir.join("tape-62.jsonl"), &[record(1, 20, "new tape")]);
    let mut diverged = original.clone();
    diverged.meta = Value::Null;
    write_jsonl(&diverged_path, &[diverged]);
    let error = store.import_jsonl(&dir).await.unwrap_err().to_string();
    assert!(
        error.contains("\"z\"") && error.contains("diverges"),
        "{error}"
    );
    assert_eq!(store.read("a").await.unwrap(), stable[..1]);
    assert!(store.read("b").await.unwrap().is_empty());
    assert_eq!(store.read("z").await.unwrap(), [original]);
}

#[tokio::test]
async fn import_rolls_back_insertions_when_read_back_differs() {
    let scratch = ScratchDir::new();
    let dir = scratch.source_dir();
    let store = scratch.store();
    let original = store
        .append("existing", user("already present"), Value::Null)
        .await
        .unwrap();
    write_jsonl(&dir.join("tape-61.jsonl"), &[record(1, 10, "valid")]);
    write_jsonl(
        &dir.join("tape-62.jsonl"),
        &[record(2, 30, "out of order"), record(1, 20, "earlier id")],
    );

    let error = store.import_jsonl(&dir).await.unwrap_err().to_string();
    assert!(
        error.contains("verification failed") && error.contains("\"b\""),
        "{error}"
    );
    assert_eq!(store.read("existing").await.unwrap(), [original]);
    assert!(store.read("a").await.unwrap().is_empty());
    assert!(store.read("b").await.unwrap().is_empty());
}

#[tokio::test]
async fn import_rejects_unexpected_directory_entries() {
    let scratch = ScratchDir::new();
    let dir = scratch.source_dir();
    let store = scratch.store();
    write_jsonl(&dir.join("tape-61.jsonl"), &[record(1, 10, "valid")]);
    for filename in [
        "unexpected.txt",
        "tape-6C.jsonl",
        "tape-ff.jsonl",
        "tape-a.jsonl",
        "tape-.jsonl",
    ] {
        let path = dir.join(filename);
        fs::write(&path, b"").unwrap();
        let error = store.import_jsonl(&dir).await.unwrap_err();
        assert!(error.to_string().contains(filename), "{error}");
        assert!(store.read("a").await.unwrap().is_empty());
        fs::remove_file(path).unwrap();
    }
    fs::create_dir(dir.join("tape-62.jsonl")).unwrap();
    let error = store.import_jsonl(&dir).await.unwrap_err();
    assert!(error.to_string().contains("tape-62.jsonl"), "{error}");
    assert!(store.read("a").await.unwrap().is_empty());
}

#[tokio::test]
async fn import_ignores_dotfiles_and_a_crash_tail() {
    let scratch = ScratchDir::new();
    let dir = scratch.source_dir();
    let store = scratch.store();
    let jsonl = JsonlTapeStore::new(&dir).unwrap();
    let entry = jsonl
        .append("log", user("完整"), Value::Null)
        .await
        .unwrap();
    let path = dir.join("tape-6c6f67.jsonl");
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"id\":\xff")
        .unwrap();
    let before = fs::read(&path).unwrap();
    fs::write(dir.join(".DS_Store"), b"ignored").unwrap();

    assert_eq!(
        store.import_jsonl(&dir).await.unwrap(),
        ImportReport {
            tapes_inserted: 1,
            entries_imported: 1,
            ..Default::default()
        }
    );
    assert_eq!(store.read("log").await.unwrap(), [entry]);
    assert_eq!(fs::read(path).unwrap(), before);
}

#[tokio::test]
async fn import_rejects_bad_jsonl_in_the_middle() {
    let scratch = ScratchDir::new();
    let dir = scratch.source_dir();
    let store = scratch.store();
    write_jsonl(&dir.join("tape-61.jsonl"), &[record(1, 10, "valid tape")]);
    let first = serde_json::to_string(&record(1, 10, "first")).unwrap();
    let last = serde_json::to_string(&record(2, 20, "last")).unwrap();
    fs::write(
        dir.join("tape-62.jsonl"),
        format!("{first}\ninvalid\n{last}\n"),
    )
    .unwrap();

    let error = store.import_jsonl(&dir).await.unwrap_err().to_string();
    assert!(
        error.contains("\"b\"") && error.contains("line 2"),
        "{error}"
    );
    assert!(store.read("a").await.unwrap().is_empty());
    assert!(store.read("b").await.unwrap().is_empty());
}

#[tokio::test]
async fn round_trip_preserves_provider_data_unicode_and_large_tool_results() {
    let scratch = ScratchDir::new();
    let store = scratch.store();
    let tape = "日志";
    let mut written = Vec::new();
    for provider_data in [
        Some(Value::Null),
        None,
        Some(json!({"exact": 0.9999999999999999, "u64": u64::MAX})),
    ] {
        let message = Message::Assistant(AssistantMessage {
            content: "你好 café 🌏".into(),
            tool_calls: vec![],
            provider_data,
        });
        written.push(
            store
                .append(tape, EntryKind::Message(message), Value::Null)
                .await
                .unwrap(),
        );
    }
    let tool = Message::Tool(ToolResult {
        call_id: "one".into(),
        name: "large".into(),
        content: "输出\n".repeat(300_000),
        is_error: false,
        images: Vec::new(),
    });
    written.push(
        store
            .append(
                tape,
                EntryKind::Message(tool),
                json!({"fraction": 0.9999999999999999}),
            )
            .await
            .unwrap(),
    );
    assert_eq!(store.read(tape).await.unwrap(), written);

    let db = Connection::open(scratch.database()).unwrap();
    let (meta, payload): (Option<String>, String) = db
        .query_row(
            "SELECT meta, payload FROM entries WHERE tape = ? AND id = 1",
            [tape],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(meta, None);
    assert_eq!(
        payload,
        r#"{"role":"assistant","data":{"content":"你好 café 🌏","tool_calls":[],"provider_data":null}}"#
    );
    let payload: String = db
        .query_row(
            "SELECT payload FROM entries WHERE tape = ? AND id = 2",
            [tape],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        payload,
        r#"{"role":"assistant","data":{"content":"你好 café 🌏","tool_calls":[]}}"#
    );
}

#[tokio::test]
async fn transcript_view_extracts_conversation_and_event_fields() {
    let scratch = ScratchDir::new();
    let tape = Tape::new("log", Arc::new(scratch.store()));
    let assistant = Message::Assistant(AssistantMessage {
        content: "checking".into(),
        tool_calls: vec![ToolCall {
            id: "one".into(),
            name: "lookup".into(),
            arguments: json!({"limit": 1}),
        }],
        provider_data: None,
    });
    let failed = Message::Tool(ToolResult {
        call_id: "one".into(),
        name: "lookup".into(),
        content: "failed".into(),
        is_error: true,
        images: Vec::new(),
    });
    for message in [
        Message::System("instructions".into()),
        Message::User("question".into()),
        assistant,
        failed,
    ] {
        tape.append(EntryKind::Message(message), json!({"run_id": "run-1"}))
            .await
            .unwrap();
    }
    tape.handoff("phase", json!({"state": true})).await.unwrap();
    tape.event("audit", json!({"result": 1})).await.unwrap();

    let db = Connection::open(scratch.database()).unwrap();
    let mut statement = db
        .prepare(
            "SELECT role, name, text, tool_calls, is_error, run_id FROM transcript ORDER BY seq",
        )
        .unwrap();
    let mut rows = statement.query([]).unwrap();
    let calls = r#"[{"id":"one","name":"lookup","arguments":{"limit":1}}]"#;
    for expected in [
        (
            Some("system"),
            None,
            "instructions",
            None,
            None,
            Some("run-1"),
        ),
        (Some("user"), None, "question", None, None, Some("run-1")),
        (
            Some("assistant"),
            None,
            "checking",
            Some(calls),
            None,
            Some("run-1"),
        ),
        (
            Some("tool"),
            Some("lookup"),
            "failed",
            None,
            Some(true),
            Some("run-1"),
        ),
        (None, Some("phase"), r#"{"state":true}"#, None, None, None),
        (None, Some("audit"), r#"{"result":1}"#, None, None, None),
    ] {
        let row = rows.next().unwrap().unwrap();
        let actual = (
            row.get_ref(0).unwrap().as_str_or_null().unwrap(),
            row.get_ref(1).unwrap().as_str_or_null().unwrap(),
            row.get_ref(2).unwrap().as_str().unwrap(),
            row.get_ref(3).unwrap().as_str_or_null().unwrap(),
            row.get::<_, Option<bool>>(4).unwrap(),
            row.get_ref(5).unwrap().as_str_or_null().unwrap(),
        );
        assert_eq!(actual, expected);
    }
    assert!(rows.next().unwrap().is_none());
}

#[tokio::test]
async fn selected_tapes_share_one_append_sequence() {
    let scratch = ScratchDir::new();
    let store = scratch.store();
    let first = store
        .append("chat", user("one"), Value::Null)
        .await
        .unwrap();
    store
        .append("unrelated", user("omit"), Value::Null)
        .await
        .unwrap();
    let second = store
        .append("chat~t2", user("two"), Value::Null)
        .await
        .unwrap();
    let third = store
        .append("chat", user("three"), Value::Null)
        .await
        .unwrap();
    assert!(store.entries_for_tapes(&[]).await.unwrap().is_empty());
    let selected = store
        .entries_for_tapes(&["chat~t2".into(), "chat".into(), "chat".into()])
        .await
        .unwrap();
    let rows: Vec<_> = selected
        .into_iter()
        .map(|row| (row.seq, row.tape, row.entry))
        .collect();
    assert_eq!(
        store.entry_sequence("chat", first.id).await.unwrap(),
        Some(1)
    );
    assert_eq!(
        store.entry_sequence("chat~t2", second.id).await.unwrap(),
        Some(3)
    );
    assert_eq!(
        store.tape_for_sequence(3).await.unwrap().as_deref(),
        Some("chat~t2")
    );
    assert_eq!(store.entry_sequence("chat", 99).await.unwrap(), None);
    assert_eq!(store.tape_for_sequence(99).await.unwrap(), None);
    assert_eq!(
        store.latest_sequence("chat", |_| true).await.unwrap(),
        Some(4)
    );
    assert_eq!(
        store
            .latest_sequence("chat", |entry| entry.id < 2)
            .await
            .unwrap(),
        Some(1)
    );
    assert_eq!(
        store
            .latest_sequence("chat~t2", |entry| entry.id > 1)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        rows,
        [
            (1, "chat".into(), first),
            (3, "chat~t2".into(), second),
            (4, "chat".into(), third)
        ]
    );
    assert_eq!(
        Connection::open(scratch.database())
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn transcript_tapes_excludes_internal_frames_and_empty_tapes() {
    let scratch = ScratchDir::new();
    let store = scratch.store();
    store
        .append("chat", user("moved earlier"), json!({"source": "retopic"}))
        .await
        .unwrap();
    let first = store
        .append("chat", user("visible first"), Value::Null)
        .await
        .unwrap();
    store
        .append("chat", user(MOVE_IGNORE_FRAME), Value::Null)
        .await
        .unwrap();
    let second = store
        .append(
            "chat",
            EntryKind::Event {
                name: "record".into(),
                data: json!({"ok": true}),
            },
            Value::Null,
        )
        .await
        .unwrap();
    store
        .append(
            "chat",
            EntryKind::Event {
                name: "topic_input".into(),
                data: json!({"message_id": "m-1"}),
            },
            Value::Null,
        )
        .await
        .unwrap();
    store
        .append("legacy_only", user("hidden"), json!({"source": "retopic"}))
        .await
        .unwrap();
    store
        .append("legacy_only", user(MOVE_IGNORE_FRAME), Value::Null)
        .await
        .unwrap();
    store
        .append(
            "legacy_only",
            EntryKind::Event {
                name: "topic_input".into(),
                data: json!({"message_id": "m-2"}),
            },
            Value::Null,
        )
        .await
        .unwrap();

    // Give each row a distinct timestamp so hidden bounds would skew min/max if included.
    let db = Connection::open(scratch.database()).unwrap();
    db.execute("UPDATE entries SET at = seq * 100", []).unwrap();
    drop(db);

    let raw = store.tapes().await.unwrap();
    assert_eq!(raw.len(), 2);
    let raw_chat = raw.iter().find(|tape| tape.name == "chat").unwrap();
    assert_eq!(raw_chat.entries, 5);
    assert_eq!((raw_chat.first_at, raw_chat.last_at), (100, 500));

    let visible = store.transcript_tapes().await.unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].name, "chat");
    assert_eq!(visible[0].entries, 2);
    assert_eq!(visible[0].first_at, first.id * 100);
    assert_eq!(visible[0].last_at, second.id * 100);

    let page = store
        .transcript_page_for_tapes(&["chat".into()], None, None, 50)
        .await
        .unwrap();
    assert_eq!(page.entries.len() as u64, visible[0].entries);
}

#[tokio::test]
async fn record_window_and_filtered_search_handle_around_lookahead_and_large_tables() {
    let scratch = ScratchDir::new();
    let store = scratch.store();
    for index in 1..=2_500_u64 {
        let tape = if index % 2 == 0 { "chat~t2" } else { "chat" };
        let text = if index == 1_234 {
            "特别备份校验 Élan marker".into()
        } else {
            format!("ordinary row {index}")
        };
        store.append(tape, user(&text), Value::Null).await.unwrap();
    }

    let tapes = vec!["chat".into(), "chat~t2".into()];
    let centered = store
        .record_window_for_tapes(&tapes, None, None, Some(1_234), 9, 4)
        .await
        .unwrap();
    let seqs: Vec<_> = centered.entries.iter().map(|row| row.seq).collect();
    assert_eq!(seqs, (1_231..=1_239).collect::<Vec<_>>());
    assert_eq!(
        centered
            .lookahead
            .iter()
            .map(|row| row.seq)
            .collect::<Vec<_>>(),
        vec![1_240, 1_241, 1_242, 1_243]
    );
    assert!(centered.more_before);
    assert!(centered.more_after);

    let near_tail = store
        .record_window_for_tapes(&tapes, None, None, Some(2_499), 6, 4)
        .await
        .unwrap();
    assert_eq!(
        near_tail
            .entries
            .iter()
            .map(|row| row.seq)
            .collect::<Vec<_>>(),
        (2_495..=2_500).collect::<Vec<_>>()
    );
    assert!(near_tail.lookahead.is_empty());
    assert!(near_tail.more_before);
    assert!(!near_tail.more_after);

    let hits = store
        .search_records_for_tapes("备份 ÉLAN", Some(&tapes), None, 10, |row, terms| {
            let EntryKind::Message(Message::User(text)) = row.entry.kind else {
                return Vec::new();
            };
            let lower = text.to_lowercase();
            if !terms.iter().all(|term| lower.contains(term)) {
                return Vec::new();
            }
            vec![cortana_store_sqlite::TranscriptHit {
                tape: row.tape,
                id: row.seq,
                at: row.entry.at,
                role: Some("user"),
                name: None,
                text,
                section: Some("user"),
                call_id: None,
                is_error: false,
            }]
        })
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, 1_234);
    assert!(hits[0].text.contains("特别备份校验"));
}
