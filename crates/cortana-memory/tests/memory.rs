use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use cortana_core::{
    Agent, AssistantMessage, BoxError, Delta, EntryKind, InMemoryTapeStore, LlmRequest,
    LlmResponse, Message, Model, RunContext, RunOptions, Tape, Tool, ToolCall, ToolContext,
    ToolResult, Usage,
};
use cortana_memory::Memory;
use serde_json::{Value, json};

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "cortana-memory-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn dir(&self) -> PathBuf {
        self.0.join("notes")
    }

    fn memory(&self) -> Memory {
        Memory::open(self.dir()).unwrap()
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.dir().join(".state.json")).unwrap()).unwrap()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

async fn call(tool: &dyn Tool, args: Value) -> Result<String, BoxError> {
    let ctx = ToolContext {
        run: run_context(Tape::new("test", Arc::new(InMemoryTapeStore::default()))),
        call: ToolCall {
            id: "call".into(),
            name: tool.spec().name,
            arguments: args.clone(),
        },
    };
    tool.call(&ctx, args).await
}

fn run_context(tape: Tape) -> RunContext {
    RunContext {
        run_id: "test".into(),
        tape,
        state: Arc::default(),
        step: 0,
    }
}

async fn register(memory: &Memory, tape: Tape) {
    memory
        .hook()
        .on_run_start(&run_context(tape), "text")
        .await
        .unwrap();
}

async fn create(memory: &Memory, path: &str, text: &str) {
    call(
        &*memory.tool(),
        json!({"command":"create","path":path,"file_text":text}),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn rejects_paths_outside_the_model_facing_root_and_reserved_components() {
    let temp = Temp::new();
    let memory = temp.memory();
    let tool = memory.tool();
    for path in [
        "",
        "/",
        "/tmp/elsewhere.md",
        "/memory/x",
        "..",
        "../escape",
        "/memories/../outside",
        "dir/./note",
        ".",
        ".state.json",
        "dir/.hidden",
        "x\\y",
        "bad\0name",
        "/memories/",
        "a//b",
        "/memories//double",
        "a/",
    ] {
        for command in ["view", "create", "delete"] {
            let args = json!({"command":command,"path":path,"file_text":"ignored"});
            let error = call(&*tool, args).await.unwrap_err().to_string();
            assert!(
                error.contains("invalid memory path"),
                "{command} {path:?}: {error}"
            );
        }
    }
    assert!(
        call(&*tool, json!({"command":"delete","path":"/memories"}))
            .await
            .is_err()
    );
    assert!(
        call(
            &*tool,
            json!({"command":"rename","old_path":"/memories","new_path":"there"})
        )
        .await
        .is_err()
    );
    assert_eq!(
        call(&*tool, json!({"command":"view","path":"/memories"}))
            .await
            .unwrap(),
        "/memories\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn symlinks_and_hardlinks_cannot_expose_or_modify_files_outside_memory() {
    use std::os::unix::fs::symlink;
    let temp = Temp::new();
    let memory = temp.memory();
    let outside = temp.0.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("private.md"), "private").unwrap();
    symlink(&outside, temp.dir().join("linked-dir")).unwrap();
    symlink(
        outside.join("private.md"),
        temp.dir().join("linked-file.md"),
    )
    .unwrap();
    fs::hard_link(outside.join("private.md"), temp.dir().join("hardlink.md")).unwrap();
    let tool = memory.tool();
    for path in ["linked-dir/private.md", "linked-file.md", "hardlink.md"] {
        assert!(
            call(&*tool, json!({"command":"view","path":path}))
                .await
                .is_err()
        );
        assert!(
            call(
                &*tool,
                json!({"command":"str_replace","path":path,"old_str":"private","new_str":"changed"})
            )
            .await
            .is_err()
        );
    }
    assert!(
        call(
            &*tool,
            json!({"command":"create","path":"linked-dir/new.md","file_text":"escape"})
        )
        .await
        .is_err()
    );
    assert!(
        call(
            &*tool,
            json!({"command":"create","path":"linked-file.md","file_text":"escape"})
        )
        .await
        .is_err()
    );
    fs::create_dir(temp.dir().join("nested")).unwrap();
    symlink(&outside, temp.dir().join("nested/link")).unwrap();
    call(&*tool, json!({"command":"delete","path":"nested"}))
        .await
        .unwrap();
    assert_eq!(
        fs::read_to_string(outside.join("private.md")).unwrap(),
        "private"
    );
    assert!(!outside.join("new.md").exists());
    create(&memory, "note.md", "private and remembered here").await;
    assert_eq!(
        call(&*memory.search_tool(), json!({"query":"private"}))
            .await
            .unwrap(),
        "/memories/note.md\n  1\tprivate and remembered here\n"
    );
}

#[tokio::test]
async fn memory_search_requires_all_terms_and_reports_numbered_matching_lines() {
    let temp = Temp::new();
    let memory = temp.memory();
    create(
        &memory,
        "a.md",
        "Heading\nCafé\nunrelated\nIris\nIRIS at the café\nCafé again",
    )
    .await;
    create(&memory, "nested/deep/note.md", "IRIS and CAFÉ").await;
    create(&memory, "partial.md", "Only Iris here").await;
    for path in [".state.json", ".secret.md"] {
        fs::write(temp.dir().join(path), "Iris and café").unwrap();
    }
    fs::create_dir(temp.dir().join(".hidden")).unwrap();
    fs::write(temp.dir().join(".hidden/note.md"), "Iris and café").unwrap();
    fs::write(temp.dir().join("binary"), [0xff]).unwrap();

    let search = memory.search_tool();
    assert_eq!(search.spec().name, "memory_search");
    let first = "/memories/a.md\n  2\tCafé\n  4\tIris\n  5\tIRIS at the café\n";
    assert_eq!(
        call(&*search, json!({"query":"  CAFÉ\t iRiS  "}))
            .await
            .unwrap(),
        format!("{first}/memories/nested/deep/note.md\n  1\tIRIS and CAFÉ\n")
    );
    assert_eq!(
        call(&*search, json!({"query":"iris café","limit":1}))
            .await
            .unwrap(),
        first
    );
    for args in [
        json!({"query":"missing"}),
        json!({"query":" \t"}),
        json!({"query":"iris","limit":0}),
    ] {
        assert_eq!(
            call(&*search, args).await.unwrap(),
            "No matching memory notes."
        );
    }
}

#[tokio::test]
async fn memory_search_defaults_to_ten_files() {
    let temp = Temp::new();
    let memory = temp.memory();
    for i in 0..12 {
        create(&memory, &format!("note-{i:02}.md"), "common term").await;
    }
    let search = memory.search_tool();
    let found = call(&*search, json!({"query":"common"})).await.unwrap();
    assert_eq!(
        found
            .lines()
            .filter(|line| line.starts_with("/memories/"))
            .count(),
        10
    );
}

#[tokio::test]
async fn creates_views_edits_inserts_renames_and_deletes_notes_atomically() {
    let temp = Temp::new();
    let memory = temp.memory();
    let tool = memory.tool();
    create(
        &memory,
        "/memories/topic/note.md",
        "first\nunique\nrepeat\nrepeat",
    )
    .await;
    create(&memory, "topic/deep/hidden-by-depth.md", "deep").await;
    fs::write(temp.dir().join(".hidden"), "internal").unwrap();
    let tree = call(&*tool, json!({"command":"view","path":"/memories"}))
        .await
        .unwrap();
    let lines = tree.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0], "/memories");
    assert!(lines[1].starts_with("  topic/ (") && lines[1].ends_with(" bytes)"));
    assert!(lines[2].starts_with("    deep/ (") && lines[2].ends_with(" bytes)"));
    assert_eq!(lines[3], "    note.md (26 bytes)");
    let view = call(
        &*tool,
        json!({"command":"view","path":"topic/note.md","view_range":[2,3]}),
    )
    .await
    .unwrap();
    assert_eq!(view, "2\tunique\n3\trepeat\n");
    for (needle, count) in [("missing", 0), ("repeat", 2)] {
        let result = call(&*tool, json!({"command":"str_replace","path":"topic/note.md","old_str":needle,"new_str":"wrong"})).await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains(&format!("matched {count} times"))
        );
    }
    call(&*tool, json!({"command":"str_replace","path":"topic/note.md","old_str":"unique","new_str":"replaced"})).await.unwrap();
    for (line, text) in [(0, "header"), (2, "middle\nline"), (7, "tail")] {
        call(&*tool, json!({"command":"insert","path":"topic/note.md","insert_line":line,"insert_text":text})).await.unwrap();
    }
    let edited = "header\nfirst\nmiddle\nline\nreplaced\nrepeat\nrepeat\ntail";
    assert_eq!(
        fs::read_to_string(temp.dir().join("topic/note.md")).unwrap(),
        edited
    );
    assert!(call(&*tool, json!({"command":"insert","path":"topic/note.md","insert_line":100,"insert_text":"invalid"})).await.is_err());
    create(&memory, "topic/collision.md", "original").await;
    let collision = call(
        &*tool,
        json!({"command":"rename","old_path":"topic/note.md","new_path":"topic/collision.md"}),
    )
    .await
    .unwrap_err();
    assert!(collision.to_string().contains("already exists"));
    assert_eq!(
        fs::read_to_string(temp.dir().join("topic/collision.md")).unwrap(),
        "original"
    );
    let moved = "archive/nested/moved.md";
    call(
        &*tool,
        json!({"command":"rename","old_path":"topic/note.md","new_path":moved}),
    )
    .await
    .unwrap();
    assert!(!temp.dir().join("topic/note.md").exists());
    assert_eq!(fs::read_to_string(temp.dir().join(moved)).unwrap(), edited);
    assert!(
        call(
            &*tool,
            json!({"command":"rename","old_path":"topic/missing.md","new_path":"unused/nested/moved.md"}),
        )
        .await
        .is_err()
    );
    assert!(!temp.dir().join("unused").exists());
    create(&memory, moved, "overwrite").await;
    assert_eq!(
        fs::read_to_string(temp.dir().join(moved)).unwrap(),
        "overwrite"
    );
    call(&*tool, json!({"command":"delete","path":moved}))
        .await
        .unwrap();
    call(&*tool, json!({"command":"delete","path":"archive"}))
        .await
        .unwrap();
    call(&*tool, json!({"command":"delete","path":"topic"}))
        .await
        .unwrap();
    assert_eq!(
        fs::read_dir(temp.dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>(),
        [".hidden"]
    );
}

#[tokio::test]
async fn cloned_handles_serialize_read_modify_write_operations() {
    let temp = Temp::new();
    let memory = temp.memory();
    create(&memory, "shared.md", "left right").await;
    let a = memory.tool();
    let b = memory.clone().tool();
    let (left, right) = tokio::join!(
        call(
            &*a,
            json!({"command":"str_replace","path":"shared.md","old_str":"left","new_str":"L"})
        ),
        call(
            &*b,
            json!({"command":"str_replace","path":"shared.md","old_str":"right","new_str":"R"})
        ),
    );
    left.unwrap();
    right.unwrap();
    assert_eq!(
        fs::read_to_string(temp.dir().join("shared.md")).unwrap(),
        "L R"
    );
}

type Reply = Result<LlmResponse, &'static str>;

struct Script {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<LlmRequest>>,
}

impl Script {
    fn new(replies: impl IntoIterator<Item = Reply>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into_iter().collect()),
            requests: Mutex::default(),
        })
    }
}

#[async_trait]
impl Model for Script {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        self.requests.lock().unwrap().push(request.clone());
        Ok(self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected model call")?)
    }
}

fn answer(text: &str) -> Reply {
    Ok(LlmResponse {
        message: AssistantMessage {
            content: text.into(),
            ..Default::default()
        },
        usage: Usage {
            input_tokens: 5,
            output_tokens: 2,
        },
    })
}

fn edit_note(path: &str, text: &str) -> Reply {
    Ok(LlmResponse {
        message: AssistantMessage {
            tool_calls: vec![ToolCall {
                id: "create".into(),
                name: "memory".into(),
                arguments: json!({"command":"create","path":path,"file_text":text}),
            }],
            ..Default::default()
        },
        usage: Usage {
            input_tokens: 3,
            output_tokens: 2,
        },
    })
}

#[tokio::test]
async fn hook_registers_tape_and_injects_a_fresh_index_every_step() {
    let temp = Temp::new();
    let memory = temp.memory();
    let model = Script::new([
        edit_note("MEMORY.md", "A note with the exact term"),
        answer("done"),
    ]);
    let agent = Agent::builder(model.clone())
        .system_prompt("Base persona")
        .hook(memory.hook())
        .tool(memory.tool())
        .build();
    agent
        .run(
            &agent.tape("my-tape"),
            "remember this",
            RunOptions::default(),
        )
        .await
        .unwrap();
    let requests = model.requests.lock().unwrap();
    assert!(requests[0].system.starts_with("Base persona\n\n## Memory"));
    for phrase in [
        "across conversations",
        "a prediction",
        "You decide",
        "Quote critical terms verbatim",
        "Long-term memory",
        "`memory`",
        "`memory_search`",
        "Short-term memory",
        "`transcript_search` (omit the query for the latest activity)",
        "`transcript_read`",
        "Your context holds only the current topic",
        "search both memories",
    ] {
        assert!(requests[0].system.contains(phrase), "missing {phrase}");
    }
    assert!(requests[0].system.contains("MEMORY.md does not exist yet."));
    assert!(requests[1].system.contains("A note with the exact term"));
    assert!(matches!(requests[1].messages.last(), Some(Message::Tool(result)) if !result.is_error));
    assert_eq!(temp.state()["tapes"], json!(["my-tape"]));
}

#[tokio::test]
async fn index_truncates_at_200_lines_or_25000_bytes_on_a_character_boundary() {
    let temp = Temp::new();
    let memory = temp.memory();
    let hook = memory.hook();
    let run = run_context(Tape::new("a", Arc::new(InMemoryTapeStore::default())));
    let mut request = LlmRequest {
        system: String::new(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let lines = (1..=201).map(|n| format!("line {n}\n")).collect::<String>();
    create(&memory, "MEMORY.md", &lines).await;
    hook.before_llm_call(&run, &mut request).await.unwrap();
    assert!(request.system.contains("line 200\n"));
    assert!(!request.system.contains("line 201"));
    assert!(request.system.contains("[MEMORY.md truncated"));
    let prefix = "x".repeat(24_999);
    create(&memory, "MEMORY.md", &format!("{prefix}🙂unseen")).await;
    request.system.clear();
    hook.before_llm_call(&run, &mut request).await.unwrap();
    assert_eq!(
        request.system.split("### MEMORY.md\n").nth(1).unwrap(),
        format!("{prefix}\n[MEMORY.md truncated to the first 200 lines or 25 KB.]")
    );
    create(&memory, "MEMORY.md", &"x".repeat(25_000)).await;
    request.system.clear();
    hook.before_llm_call(&run, &mut request).await.unwrap();
    assert!(!request.system.contains("truncated"));
}

#[tokio::test]
async fn searches_only_registered_transcript_text_and_reads_numbered_entries() {
    let temp = Temp::new();
    let memory = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    let tape = Tape::new("test", store.clone());
    let secret = Tape::new("unregistered", store.clone());
    let dream = Tape::new("cortana:dream", store.clone());
    register(&memory, tape.clone()).await;
    register(&memory, dream.clone()).await;
    let user = |text: &str| EntryKind::Message(Message::User(text.into()));
    let first = tape
        .append(user("UTF job updates\ntoday"), Value::Null)
        .await
        .unwrap();
    tape.append(user("job alone"), Value::Null).await.unwrap();
    tape.append(
        EntryKind::Message(Message::Assistant(AssistantMessage {
            content: "find details".into(),
            tool_calls: vec![ToolCall {
                id: "call".into(),
                name: "job_lookup".into(),
                arguments: json!({"term":"utf"}),
            }],
            ..Default::default()
        })),
        Value::Null,
    )
    .await
    .unwrap();
    tape.append(
        EntryKind::Message(Message::Tool(ToolResult {
            call_id: "call".into(),
            name: "job_lookup".into(),
            content: "UTF result".into(),
            is_error: false,
        })),
        Value::Null,
    )
    .await
    .unwrap();
    tape.handoff("job anchor", json!({"state":"utf"}))
        .await
        .unwrap();
    tape.event("job event", json!("utf")).await.unwrap();
    tape.append(user(&"🙂".repeat(2001)), Value::Null)
        .await
        .unwrap();
    secret
        .append(user("UTF job SECRET"), Value::Null)
        .await
        .unwrap();
    dream
        .append(user("UTF job DREAM"), Value::Null)
        .await
        .unwrap();
    let tools = memory.transcript_tools(store);
    let search = &*tools[0];
    let read = &*tools[1];
    assert_eq!(search.spec().name, "transcript_search");
    let found = call(search, json!({"query":"uTf\t JoB"})).await.unwrap();
    let hits = found.lines().collect::<Vec<_>>();
    assert_eq!(hits.len(), 4);
    assert!(hits[0].starts_with("test#5 ") && hits[0].contains(" UTC anchor: job anchor"));
    assert!(hits[1].starts_with("test#4 ") && hits[1].contains(" UTC tool: job_lookup UTF result"));
    assert!(hits[2].starts_with("test#3 ") && hits[2].contains("job_lookup {\"term\":\"utf\"}"));
    assert!(hits[3].starts_with(&format!("test#{} ", first.id)));
    assert!(hits[3].ends_with(" UTC user: UTF job updates today"));
    assert_eq!(
        call(search, json!({"query":"UTF job","tape":"test","limit":1}))
            .await
            .unwrap(),
        hits[0]
    );
    assert!(
        call(read, json!({"tape":"unregistered"}))
            .await
            .unwrap_err()
            .to_string()
            .contains("not registered")
    );
    assert!(call(read, json!({"tape":"cortana:dream"})).await.is_err());
    assert!(
        call(search, json!({"query":"UTF","tape":"unregistered"}))
            .await
            .is_err()
    );
    let selected = call(read, json!({"tape":"test","from":6,"limit":2}))
        .await
        .unwrap();
    assert!(selected.starts_with("test#6 ") && selected.contains("UTC event: job event"));
    assert!(selected.lines().nth(1).unwrap().starts_with("test#7 "));
    assert_eq!(selected.chars().filter(|&ch| ch == '🙂').count(), 2000);
    assert!(selected.ends_with("…\n"));
    assert_eq!(temp.state()["tapes"], json!(["test"]));
}

#[tokio::test]
async fn transcript_search_lists_latest_activity_across_chats_and_tasks_without_a_query() {
    let temp = Temp::new();
    let memory = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    for (name, text) in [
        ("cli", "Chat update"),
        ("cortana:task:1", "Task update"),
        ("cortana:dream", "Dream update"),
    ] {
        let tape = Tape::new(name, store.clone());
        register(&memory, tape.clone()).await;
        tape.append(EntryKind::Message(Message::User(text.into())), Value::Null)
            .await
            .unwrap();
    }
    let tools = memory.transcript_tools(store);
    let search = &*tools[0];
    let found = call(search, json!({})).await.unwrap();
    let hits: Vec<_> = found.lines().collect();
    assert_eq!(hits.len(), 2);
    assert!(hits[0].starts_with("cortana:task:1#1 ") && hits[0].ends_with("user: Task update"));
    assert!(hits[1].starts_with("cli#1 ") && hits[1].ends_with("user: Chat update"));
    assert_eq!(call(search, json!({"query":"  \t"})).await.unwrap(), found);
    assert_eq!(
        call(search, json!({"query":"update"})).await.unwrap(),
        found
    );
    assert_eq!(call(search, json!({"limit":1})).await.unwrap(), hits[0]);
}

#[tokio::test]
async fn dream_edits_notes_and_checkpoints_only_successful_tape_coverage() {
    let temp = Temp::new();
    let memory = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    let unused = Script::new([]);
    assert!(
        memory
            .dream(unused.clone(), store.clone())
            .await
            .unwrap()
            .skipped
    );
    assert!(unused.requests.lock().unwrap().is_empty());
    assert!(!temp.dir().join(".state.json").exists());

    let tape = Tape::new("source", store.clone());
    register(&memory, tape.clone()).await;
    assert!(
        memory
            .dream(unused.clone(), store.clone())
            .await
            .unwrap()
            .skipped
    );
    let first = tape
        .append(
            EntryKind::Message(Message::User("verified phrase".into())),
            Value::Null,
        )
        .await
        .unwrap();
    let second = tape.handoff("new", Value::Null).await.unwrap();
    create(
        &memory,
        "MEMORY.md",
        "[missing](missing.md#target)\n[valid](notes/with%20space.md)",
    )
    .await;
    create(&memory, "notes/with space.md", "[valid parent](../MEMORY.md)\n[other][ref]\n\n[ref]: missing-in-notes.md \"Title\"\n\n`[code](ignored.md)`\n[web](https://example.com/no.md)").await;

    let report = memory
        .dream(
            Script::new([
                edit_note("report.md", "verified source#1"),
                answer("Consolidated"),
            ]),
            store.clone(),
        )
        .await
        .unwrap();
    assert!(!report.skipped);
    assert_eq!((report.tapes, report.entries, report.steps), (1, 2, 2));
    assert_eq!(
        report.usage,
        Usage {
            input_tokens: 8,
            output_tokens: 4
        }
    );
    assert_eq!(report.text, "Consolidated");
    assert_eq!(
        fs::read_to_string(temp.dir().join("report.md")).unwrap(),
        "verified source#1"
    );
    let checkpoint = temp.state();
    assert_eq!(checkpoint["dreamed_through"], json!({"source":2}));
    assert!(checkpoint.get("last_dream_at").is_none());
    assert_eq!(checkpoint["tapes"], json!(["source"]));
    let log = Tape::new("cortana:dream", store.clone())
        .entries()
        .await
        .unwrap();
    assert!(
        matches!(&log[0].kind, EntryKind::Anchor {name, state} if name == "dream" && state.is_null())
    );
    let EntryKind::Message(Message::User(prompt)) = &log[1].kind else {
        panic!("missing dream prompt")
    };
    let coverage = prompt.lines().nth(1).unwrap();
    assert!(coverage.starts_with(&format!("- source#{}–{} (2 entries, ", first.id, second.id)));
    assert_eq!(coverage.matches(" UTC").count(), 2);
    assert!(prompt.contains("Index limits: 200 lines or 25000 bytes"));
    assert!(prompt.contains("MEMORY.md has 2 lines") && prompt.contains("with space.md ("));
    let broken = prompt.split("## Broken relative links\n").nth(1).unwrap();
    assert_eq!(
        broken.lines().collect::<Vec<_>>(),
        [
            "- MEMORY.md → missing.md#target",
            "- notes/with space.md → missing-in-notes.md"
        ]
    );

    let mut legacy = checkpoint;
    legacy["last_dream_at"] = json!(1_700_000_000_000_u64);
    fs::write(temp.dir().join(".state.json"), legacy.to_string()).unwrap();
    let reopened = Memory::open(temp.dir()).unwrap();
    assert!(
        reopened
            .dream(unused.clone(), store.clone())
            .await
            .unwrap()
            .skipped
    );
    tape.append(
        EntryKind::Message(Message::User("another detail".into())),
        Value::Null,
    )
    .await
    .unwrap();
    let failing = Script::new([
        edit_note("partial.md", "work so far"),
        Err("offline failure"),
    ]);
    let error = reopened
        .dream(failing.clone(), store.clone())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("offline failure"));
    assert_eq!(temp.state(), legacy);
    {
        let requests = failing.requests.lock().unwrap();
        assert!(requests[0].system.contains("Transcripts are ground truth"));
        assert!(
            matches!(&requests[0].messages[..], [Message::User(new)] if new.contains("source#3–3 (1 entries"))
        );
        assert_eq!(
            requests[0]
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            [
                "memory",
                "memory_search",
                "transcript_read",
                "transcript_search"
            ]
        );
    }
    let retried = reopened
        .dream(Script::new([answer("Finished")]), store)
        .await
        .unwrap();
    assert_eq!(retried.entries, 1);
    assert_eq!(temp.state()["dreamed_through"], json!({"source":3}));
    assert!(temp.state().get("last_dream_at").is_none());
    assert!(Path::new(&temp.dir().join("partial.md")).is_file());
}
