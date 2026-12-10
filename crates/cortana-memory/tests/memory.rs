use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, OpenOptions, TryLockError},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use cortana_core::{
    Agent, AssistantMessage, BoxError, Delta, EntryKind, Hook, InMemoryTapeStore, LlmRequest,
    LlmResponse, Message, Model, RunContext, RunEvent, RunOptions, Tape, TapeEntry, TapeStore,
    Tool, ToolCall, ToolContext, ToolResult, Usage,
};
use cortana_memory::{DreamReport, Memory};
use serde_json::{Value, json};
use tokio::{sync::Notify, task::JoinHandle};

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

    fn note(&self, name: &str, text: &str) {
        let path = self.dir().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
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

async fn source_tape(memory: &Memory, store: &Arc<InMemoryTapeStore>) -> Tape {
    let tape = Tape::new("source", store.clone());
    register(memory, tape.clone()).await;
    tape.append(
        EntryKind::Message(Message::User("A new transcript entry".into())),
        Value::Null,
    )
    .await
    .unwrap();
    tape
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
    fs::create_dir(temp.dir().join("nested")).unwrap();
    symlink(&outside, temp.dir().join("nested/link")).unwrap();
    let mut rejected = Vec::new();
    for path in ["linked-dir/private.md", "linked-file.md", "hardlink.md"] {
        rejected.push(json!({"command":"view","path":path}));
        rejected.push(
            json!({"command":"str_replace","path":path,"old_str":"private","new_str":"changed"}),
        );
    }
    for path in ["linked-dir/new.md", "linked-file.md"] {
        rejected.push(json!({"command":"create","path":path,"file_text":"escape"}));
    }
    let replies = rejected
        .into_iter()
        .map(|args| tool_reply("restricted-path", "memory", args))
        .chain([
            tool_reply(
                "delete",
                "memory",
                json!({"command":"delete","path":"nested"}),
            ),
            answer("done"),
        ]);
    let store = Arc::new(InMemoryTapeStore::default());
    source_tape(&memory, &store).await;
    memory
        .dream(Script::new(replies), store.clone())
        .await
        .unwrap();
    let entries = store.read("cortana:dream").await.unwrap();
    let results: Vec<_> = tool_results(&entries).collect();
    assert_eq!(results.len(), 9);
    assert!(results[..8].iter().all(|result| result.is_error));
    assert!(!results[8].is_error);
    assert!(!temp.dir().join("nested").exists());
    assert_eq!(
        fs::read_to_string(outside.join("private.md")).unwrap(),
        "private"
    );
    assert!(!outside.join("new.md").exists());
    temp.note("note.md", "private and remembered here");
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
    temp.note(
        "a.md",
        "Heading\nCafé\nunrelated\nIris\nIRIS at the café\nCafé again",
    );
    temp.note("nested/deep/note.md", "IRIS and CAFÉ");
    temp.note("partial.md", "Only Iris here");
    for path in [".state.json", ".secret.md"] {
        fs::write(temp.dir().join(path), "Iris and café").unwrap();
    }
    fs::create_dir(temp.dir().join(".hidden")).unwrap();
    fs::write(temp.dir().join(".hidden/note.md"), "Iris and café").unwrap();
    fs::write(temp.dir().join("binary"), [0xff]).unwrap();

    let search = memory.search_tool();
    assert_eq!(search.spec().name, "memory_search");
    assert!(search.spec().description.contains("1-3 distinct keywords"));
    assert!(
        memory
            .tool()
            .spec()
            .description
            .contains("labeled by entity/topic")
    );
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
        temp.note(&format!("note-{i:02}.md"), "common term");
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
async fn views_and_edits_short_term_notes_with_existing_line_rules() {
    let temp = Temp::new();
    let memory = temp.memory();
    let tool = memory.tool();
    temp.note("SHORT-TERM.md", "first\nunique\nrepeat\nrepeat");
    temp.note("topic/deep/hidden-by-depth.md", "deep");
    fs::write(temp.dir().join(".hidden"), "internal").unwrap();
    let tree = call(&*tool, json!({"command":"view","path":"/memories"}))
        .await
        .unwrap();
    let lines = tree.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[0], "/memories");
    assert_eq!(lines[1], "  SHORT-TERM.md (26 bytes)");
    assert!(lines[2].starts_with("  topic/ (") && lines[2].ends_with(" bytes)"));
    assert!(lines[3].starts_with("    deep/ (") && lines[3].ends_with(" bytes)"));
    let view = call(
        &*tool,
        json!({"command":"view","path":"SHORT-TERM.md","view_range":[2,3]}),
    )
    .await
    .unwrap();
    assert_eq!(view, "2\tunique\n3\trepeat\n");
    for (needle, count) in [("missing", 0), ("repeat", 2)] {
        let result = call(&*tool, json!({"command":"str_replace","path":"SHORT-TERM.md","old_str":needle,"new_str":"wrong"})).await;
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains(&format!("matched {count} times"))
        );
    }
    call(&*tool, json!({"command":"str_replace","path":"SHORT-TERM.md","old_str":"unique","new_str":"replaced"})).await.unwrap();
    for (line, text) in [(0, "header"), (2, "middle\nline"), (7, "tail")] {
        call(&*tool, json!({"command":"insert","path":"SHORT-TERM.md","insert_line":line,"insert_text":text})).await.unwrap();
    }
    let edited = "header\nfirst\nmiddle\nline\nreplaced\nrepeat\nrepeat\ntail";
    assert_eq!(
        fs::read_to_string(temp.dir().join("SHORT-TERM.md")).unwrap(),
        edited
    );
    assert!(call(&*tool, json!({"command":"insert","path":"SHORT-TERM.md","insert_line":100,"insert_text":"invalid"})).await.is_err());
}

#[tokio::test]
async fn cloned_handles_serialize_read_modify_write_operations() {
    let temp = Temp::new();
    let memory = temp.memory();
    temp.note("SHORT-TERM.md", "left right");
    let a = memory.tool();
    let b = memory.clone().tool();
    let (left, right) = tokio::join!(
        call(
            &*a,
            json!({"command":"str_replace","path":"SHORT-TERM.md","old_str":"left","new_str":"L"})
        ),
        call(
            &*b,
            json!({"command":"str_replace","path":"SHORT-TERM.md","old_str":"right","new_str":"R"})
        ),
    );
    left.unwrap();
    right.unwrap();
    assert_eq!(
        fs::read_to_string(temp.dir().join("SHORT-TERM.md")).unwrap(),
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
    tool_reply(
        "create",
        "memory",
        json!({"command":"create","path":path,"file_text":text}),
    )
}

fn tool_reply(id: &str, name: &str, arguments: Value) -> Reply {
    Ok(LlmResponse {
        message: AssistantMessage {
            tool_calls: vec![ToolCall {
                id: id.into(),
                name: name.into(),
                arguments,
            }],
            ..Default::default()
        },
        usage: Usage {
            input_tokens: 3,
            output_tokens: 2,
        },
    })
}

fn tool_results(entries: &[TapeEntry]) -> impl Iterator<Item = &ToolResult> {
    entries.iter().filter_map(|entry| match &entry.kind {
        EntryKind::Message(Message::Tool(result)) => Some(result),
        _ => None,
    })
}

fn empty_request() -> LlmRequest {
    LlmRequest {
        system: String::new(),
        messages: Vec::new(),
        user_images: Default::default(),
        tools: Vec::new(),
        disable_tool_calls: false,
    }
}

#[tokio::test]
async fn ordinary_run_writes_only_short_term_and_records_denials_on_tape() {
    let temp = Temp::new();
    let memory = temp.memory();
    temp.note("MEMORY.md", "Café index");
    temp.note("wiki/reference.md", "Café reference");
    temp.note("wiki/SHORT-TERM.md", "Nested note");
    let calls = [
        (
            "create",
            json!({"command":"create","path":"/memories/SHORT-TERM.md","file_text":"draft Café\n"}),
        ),
        (
            "replace",
            json!({"command":"str_replace","path":"SHORT-TERM.md","old_str":"draft","new_str":"revised"}),
        ),
        (
            "insert",
            json!({"command":"insert","path":"SHORT-TERM.md","insert_line":1,"insert_text":"second line"}),
        ),
        (
            "view-short",
            json!({"command":"view","path":"SHORT-TERM.md"}),
        ),
        (
            "index",
            json!({"command":"create","path":"MEMORY.md","file_text":"bad"}),
        ),
        (
            "wiki",
            json!({"command":"str_replace","path":"/memories/wiki/reference.md","old_str":"Café","new_str":"bad"}),
        ),
        (
            "nested",
            json!({"command":"insert","path":"wiki/SHORT-TERM.md","insert_line":0,"insert_text":"bad"}),
        ),
        (
            "delete-wiki",
            json!({"command":"delete","path":"wiki/reference.md"}),
        ),
        (
            "rename-in",
            json!({"command":"rename","old_path":"wiki/reference.md","new_path":"SHORT-TERM.md"}),
        ),
        (
            "rename-out",
            json!({"command":"rename","old_path":"SHORT-TERM.md","new_path":"archive/moved.md"}),
        ),
        ("view-index", json!({"command":"view","path":"MEMORY.md"})),
        (
            "delete-short",
            json!({"command":"delete","path":"SHORT-TERM.md"}),
        ),
    ];
    let mut replies: Vec<_> = calls
        .into_iter()
        .map(|(id, args)| tool_reply(id, "memory", args))
        .collect();
    replies.insert(
        replies.len() - 1,
        tool_reply("search", "memory_search", json!({"query":"café"})),
    );
    replies.push(answer("done"));

    let agent = Agent::builder(Script::new(replies))
        .tool(memory.tool())
        .tool(memory.search_tool())
        .hook(memory.hook())
        .build();
    let tape = agent.tape("cortana:task:1");
    let output = agent
        .run(&tape, "organize notes", RunOptions::default())
        .await
        .unwrap();
    assert_eq!(output.text, "done");
    let entries = tape.entries().await.unwrap();
    let results: BTreeMap<_, _> = tool_results(&entries)
        .map(|result| (result.call_id.as_str(), result))
        .collect();
    for id in [
        "index",
        "wiki",
        "nested",
        "delete-wiki",
        "rename-in",
        "rename-out",
    ] {
        let result = results[id];
        assert!(result.is_error);
        assert!(
            result
                .content
                .contains("Outside sleep, write only to /memories/SHORT-TERM.md.")
        );
    }
    for id in [
        "create",
        "replace",
        "insert",
        "view-short",
        "view-index",
        "search",
        "delete-short",
    ] {
        assert!(!results[id].is_error, "{}", results[id].content);
    }
    assert_eq!(
        results["view-short"].content,
        "1\trevised Café\n2\tsecond line\n"
    );
    assert_eq!(results["view-index"].content, "1\tCafé index\n");
    for path in [
        "/memories/SHORT-TERM.md",
        "/memories/MEMORY.md",
        "/memories/wiki/reference.md",
    ] {
        assert!(results["search"].content.contains(path));
    }
    assert_eq!(
        fs::read_to_string(temp.dir().join("MEMORY.md")).unwrap(),
        "Café index"
    );
    assert_eq!(
        fs::read_to_string(temp.dir().join("wiki/reference.md")).unwrap(),
        "Café reference"
    );
    assert_eq!(
        fs::read_to_string(temp.dir().join("wiki/SHORT-TERM.md")).unwrap(),
        "Nested note"
    );
    assert!(!temp.dir().join("archive").exists());
    assert!(!temp.dir().join("SHORT-TERM.md").exists());
}

#[tokio::test]
async fn restricted_tool_cannot_delete_a_directory_at_the_short_term_path() {
    let temp = Temp::new();
    let memory = temp.memory();
    temp.note("SHORT-TERM.md/nested.md", "A legacy note");
    let agent = Agent::builder(Script::new([
        tool_reply(
            "delete",
            "memory",
            json!({"command":"delete","path":"SHORT-TERM.md"}),
        ),
        answer("done"),
    ]))
    .tool(memory.tool())
    .build();
    let tape = agent.tape("cortana:dream");
    agent
        .run(&tape, "try to delete", RunOptions::default())
        .await
        .unwrap();
    let entries = tape.entries().await.unwrap();
    assert!(tool_results(&entries).next().unwrap().is_error);
    assert_eq!(
        fs::read_to_string(temp.dir().join("SHORT-TERM.md/nested.md")).unwrap(),
        "A legacy note"
    );
}

#[tokio::test]
async fn hook_registers_tape_and_refreshes_the_index_and_short_term_notes_every_step() {
    let temp = Temp::new();
    let memory = temp.memory();
    let model = Script::new([
        edit_note("SHORT-TERM.md", "A note with the exact term"),
        answer("done"),
    ]);
    let agent = Agent::builder(model.clone())
        .system_prompt("Base persona")
        .hook(memory.hook())
        .tool(memory.tool())
        .build();
    let mut update_index = |event| {
        if matches!(event, RunEvent::ToolEnd(result) if !result.is_error) {
            temp.note("MEMORY.md", "Index added between steps");
        }
    };
    agent
        .run(
            &agent.tape("my-tape"),
            "remember this",
            RunOptions {
                on_event: Some(&mut update_index),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let requests = model.requests.lock().unwrap();
    assert!(requests[0].system.starts_with("Base persona\n\n## Memory"));
    for phrase in [
        "durable knowledge across conversations",
        "a prediction",
        "You decide",
        "Quote critical terms verbatim",
        "Transcripts are the raw record of conversations and work in every chat",
        "They are the ground truth for memory.",
        "`transcript_search` (omit the query for the latest activity)",
        "`transcript_read`",
        "Short-term memory is what you write down during conversations and tasks, in /memories/SHORT-TERM.md.",
        "It stays unverified until you sleep, and outside sleep it is the only note you can edit.",
        "update an existing SHORT-TERM.md",
        "When it has content, its beginning appears after MEMORY.md below.",
        "Long-term memory is the structured notes and wiki you consolidate while you sleep",
        "MEMORY.md below is its index.",
        "What to save in SHORT-TERM.md:",
        "people and relationship context",
        "project decisions, direction changes, and why alternatives were chosen or rejected",
        "reusable tool/workflow skills",
        "Do not save transient runtime details",
        "How to retrieve:",
        "Your context holds only the current topic",
        "check memory and transcripts before drawing conclusions or asking the owner.",
        "open linked pages with `memory` (`view`)",
        "call `memory_search` with 1–3 distinct keywords",
        "Keep conversation mechanics and internal record references out of replies to the owner.",
    ] {
        assert!(requests[0].system.contains(phrase), "missing {phrase}");
    }
    assert!(
        requests[0]
            .system
            .ends_with("### MEMORY.md\nMEMORY.md does not exist yet.")
    );
    assert!(requests[1].system.ends_with(
        "### MEMORY.md\nIndex added between steps\n\n### SHORT-TERM.md (unverified and may contain errors)\nA note with the exact term"
    ));
    assert!(matches!(requests[1].messages.last(), Some(Message::Tool(result)) if !result.is_error));
    assert_eq!(temp.state()["tapes"], json!(["my-tape"]));
}

#[tokio::test]
async fn index_truncates_at_200_lines_or_25000_bytes_on_a_character_boundary() {
    let temp = Temp::new();
    let memory = temp.memory();
    let hook = memory.hook();
    let run = run_context(Tape::new("a", Arc::new(InMemoryTapeStore::default())));
    let mut request = empty_request();
    let lines = (1..=201).map(|n| format!("line {n}\n")).collect::<String>();
    temp.note("MEMORY.md", &lines);
    hook.before_llm_call(&run, &mut request).await.unwrap();
    assert!(request.system.contains("line 200\n"));
    assert!(!request.system.contains("line 201"));
    assert!(request.system.contains("[MEMORY.md truncated"));
    let prefix = "x".repeat(24_999);
    temp.note("MEMORY.md", &format!("{prefix}🙂unseen"));
    request.system.clear();
    hook.before_llm_call(&run, &mut request).await.unwrap();
    assert_eq!(
        request.system.split("### MEMORY.md\n").nth(1).unwrap(),
        format!("{prefix}\n[MEMORY.md truncated to the first 200 lines or 25 KB.]")
    );
    temp.note("MEMORY.md", &"x".repeat(25_000));
    request.system.clear();
    hook.before_llm_call(&run, &mut request).await.unwrap();
    assert!(!request.system.contains("truncated"));
}

#[tokio::test]
async fn hook_omits_a_short_term_block_when_absent_or_empty() {
    let temp = Temp::new();
    let hook = temp.memory().hook();
    let run = run_context(Tape::new("a", Arc::new(InMemoryTapeStore::default())));
    for content in [None, Some(""), Some(" \n\t")] {
        if let Some(content) = content {
            temp.note("SHORT-TERM.md", content);
        }
        let mut request = empty_request();
        hook.before_llm_call(&run, &mut request).await.unwrap();
        assert!(
            request
                .system
                .ends_with("### MEMORY.md\nMEMORY.md does not exist yet.")
        );
    }
}

#[tokio::test]
async fn short_term_preview_truncates_by_lines_and_bytes_and_the_rest_is_searchable() {
    let temp = Temp::new();
    let memory = temp.memory();
    let hook = memory.hook();
    let run = run_context(Tape::new("a", Arc::new(InMemoryTapeStore::default())));
    let mut request = empty_request();
    let lines = (1..=100).map(|n| format!("line {n}\n")).collect::<String>();
    temp.note(
        "SHORT-TERM.md",
        &format!("{lines}tail-marker beyond the line limit"),
    );
    hook.before_llm_call(&run, &mut request).await.unwrap();
    let truncated = "[SHORT-TERM.md truncated to the first 100 lines or 10 KB.]";
    assert!(request.system.contains("line 100\n"));
    assert!(request.system.ends_with(truncated));
    assert!(!request.system.contains("beyond the line limit"));
    assert_eq!(
        call(&*memory.search_tool(), json!({"query":"tail-marker"}))
            .await
            .unwrap(),
        "/memories/SHORT-TERM.md\n  101\ttail-marker beyond the line limit\n"
    );

    let prefix = "x".repeat(9_999);
    temp.note("SHORT-TERM.md", &format!("{prefix}🙂beyond the byte limit"));
    request.system.clear();
    hook.before_llm_call(&run, &mut request).await.unwrap();
    assert!(request.system.ends_with(&format!("{prefix}\n{truncated}")));
    assert!(!request.system.contains("beyond the byte limit"));
}

#[tokio::test]
async fn searches_only_registered_transcript_text_and_reads_numbered_entries() {
    let temp = Temp::new();
    let memory = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    let tape = Tape::new("test", store.clone());
    let secret = Tape::new("unregistered", store.clone());
    register(&memory, tape.clone()).await;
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
            images: Vec::new(),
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
    let tools = memory.transcript_tools(store);
    let search = &*tools[0];
    let read = &*tools[1];
    assert_eq!(search.spec().name, "transcript_search");
    assert!(
        search
            .spec()
            .description
            .contains("short, distinctive keywords")
    );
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
    assert_eq!(
        call(read, json!({"tape":"unregistered"}))
            .await
            .unwrap_err()
            .to_string(),
        "tape \"unregistered\" is not registered"
    );
    assert_eq!(
        call(search, json!({"query":"UTF","tape":"unregistered"}))
            .await
            .unwrap_err()
            .to_string(),
        "tape \"unregistered\" is not registered"
    );
    assert_eq!(
        call(read, json!({"tape":"cortana:dream"})).await.unwrap(),
        "No transcript entries in range."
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
async fn transcript_read_recovers_long_tool_results_by_unicode_scalar_offset() {
    let temp = Temp::new();
    let memory = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    let tape = Tape::new("chat", store.clone());
    register(&memory, tape.clone()).await;
    let short = "🦀é字".repeat(1_000);
    let long = format!("start\n{}\nend", "a🦀é字e\u{301}\n".repeat(8_200));
    for content in [&short, &long] {
        tape.append(
            EntryKind::Message(Message::Tool(ToolResult {
                call_id: "call".into(),
                name: "fetch".into(),
                content: content.clone(),
                is_error: false,
                images: Vec::new(),
            })),
            Value::Null,
        )
        .await
        .unwrap();
    }
    tape.handoff("after", Value::Null).await.unwrap();
    let tools = memory.transcript_tools(store);
    let read = &*tools[1];

    let result = call(read, json!({"tape":"chat","from":1,"limit":1}))
        .await
        .unwrap();
    assert_eq!(
        result.split_once(" UTC tool: ").unwrap().1,
        format!("fetch {short}\n")
    );

    let expected = format!("fetch {long}");
    let total = expected.chars().count();
    let mut reconstructed = String::new();
    for start in (0..total).step_by(20_000) {
        let mut args = json!({"tape":"chat","from":2,"char_offset":start});
        if start == 0 {
            args["limit"] = json!(1);
        }
        let page = call(read, args).await.unwrap();
        assert!(page.starts_with("chat#2 "));
        let end = (start + 20_000).min(total);
        let suffix = if end < total {
            format!(
                "\n[truncated: showing chars {start}..{end} of {total}; call transcript_read(tape=\"chat\", from=2, limit=1, char_offset={end}) to continue]\n"
            )
        } else {
            "\n".into()
        };
        let body = page
            .split_once(" UTC tool: ")
            .unwrap()
            .1
            .strip_suffix(&suffix)
            .expect("missing exact pagination suffix");
        assert_eq!(body.chars().count(), end - start);
        reconstructed.push_str(body);
    }
    assert_eq!(reconstructed, expected);

    let first_50_000: String = expected.chars().take(50_000).collect();
    for char_limit in [50_000, 50_001, usize::MAX] {
        let page = call(
            read,
            json!({"tape":"chat","from":2,"limit":1,"char_limit":char_limit}),
        )
        .await
        .unwrap();
        assert_eq!(
            page.split_once(" UTC tool: ").unwrap().1,
            format!(
                "{first_50_000}\n[truncated: showing chars 0..50000 of {total}; call transcript_read(tape=\"chat\", from=2, limit=1, char_offset=50000) to continue]\n"
            )
        );
    }
}

#[tokio::test]
async fn transcript_read_validates_character_pagination() {
    let temp = Temp::new();
    let memory = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    let tape = Tape::new("chat", store.clone());
    register(&memory, tape.clone()).await;
    tape.append(
        EntryKind::Message(Message::User("🦀é字".into())),
        Value::Null,
    )
    .await
    .unwrap();
    let tools = memory.transcript_tools(store);
    let read = &*tools[1];

    for (args, error) in [
        (
            json!({"tape":"chat","char_limit":0}),
            "char_limit must be at least 1",
        ),
        (
            json!({"tape":"chat","char_offset":1,"limit":2}),
            "char_offset requires limit=1",
        ),
        (
            json!({"tape":"chat","char_offset":1,"limit":0}),
            "char_offset requires limit=1",
        ),
    ] {
        assert_eq!(call(read, args).await.unwrap_err().to_string(), error);
    }
    for offset in [3, 4, usize::MAX] {
        assert_eq!(
            call(read, json!({"tape":"chat","char_offset":offset}))
                .await
                .unwrap(),
            format!("chat#1 has 3 characters; char_offset={offset} is past the end.\n")
        );
    }
    let last = call(read, json!({"tape":"chat","char_offset":2,"char_limit":1}))
        .await
        .unwrap();
    assert_eq!(last.split_once(" UTC user: ").unwrap().1, "字\n");
}

#[tokio::test]
async fn transcript_read_caps_combined_entry_text_and_points_to_the_next_entry() {
    let temp = Temp::new();
    let memory = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    let tape = Tape::new("chat", store.clone());
    register(&memory, tape.clone()).await;
    let first = "🙂".repeat(30_000);
    let second = "é".repeat(30_000);
    for content in [&first, &second, "The next entry"] {
        tape.append(
            EntryKind::Message(Message::User(content.into())),
            Value::Null,
        )
        .await
        .unwrap();
    }
    let tools = memory.transcript_tools(store);
    let read = &*tools[1];
    let result = call(read, json!({"tape":"chat","limit":40,"char_limit":50000}))
        .await
        .unwrap();
    let [one, two, entry_hint, batch_hint] = result.lines().collect::<Vec<_>>()[..] else {
        panic!("expected two entries and two continuation hints");
    };
    assert_eq!(one.split_once(" UTC user: ").unwrap().1, first);
    assert_eq!(two.split_once(" UTC user: ").unwrap().1, "é".repeat(20_000));
    assert_eq!(
        entry_hint,
        "[truncated: showing chars 0..20000 of 30000; call transcript_read(tape=\"chat\", from=2, limit=1, char_offset=20000) to continue]"
    );
    assert_eq!(
        batch_hint,
        "[truncated at 50000 chars; continue with from=3]"
    );
    let next = call(
        read,
        json!({"tape":"chat","from":3,"limit":40,"char_limit":50000}),
    )
    .await
    .unwrap();
    assert_eq!(
        next.split_once(" UTC user: ").unwrap().1,
        "The next entry\n"
    );
}

#[tokio::test]
async fn dream_transcripts_are_retrievable_and_latest_activity_lists_chats_and_tasks() {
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
    assert_eq!(temp.state()["tapes"], json!(["cli", "cortana:task:1"]));
    let tools = memory.transcript_tools(store);
    let search = &*tools[0];
    let found = call(search, json!({})).await.unwrap();
    let hits: Vec<_> = found.lines().collect();
    assert_eq!(hits.len(), 2);
    assert!(hits[0].starts_with("cortana:task:1#1 ") && hits[0].ends_with("user: Task update"));
    assert!(hits[1].starts_with("cli#1 ") && hits[1].ends_with("user: Chat update"));
    assert!(!found.contains("cortana:dream"));
    assert_eq!(call(search, json!({"query":"  \t"})).await.unwrap(), found);
    assert_eq!(call(search, json!({"limit":1})).await.unwrap(), hits[0]);

    let global_query = call(search, json!({"query":"update"})).await.unwrap();
    assert_eq!(global_query, found);
    assert!(!global_query.contains("cortana:dream"));
    assert_eq!(
        call(search, json!({"query":"Dream"})).await.unwrap(),
        "No matching transcript entries."
    );

    let dream = call(search, json!({"tape":"cortana:dream"})).await.unwrap();
    assert!(dream.starts_with("cortana:dream#1 ") && dream.ends_with("user: Dream update"));
    assert_eq!(
        call(
            search,
            json!({"tape":"cortana:dream","query":"DREAM update"})
        )
        .await
        .unwrap(),
        dream
    );
    assert_eq!(
        call(
            &*tools[1],
            json!({"tape":"cortana:dream","from":1,"limit":1})
        )
        .await
        .unwrap(),
        format!("{dream}\n")
    );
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
    temp.note(
        "MEMORY.md",
        "[missing](missing.md#target)\n[valid](notes/with%20space.md)",
    );
    temp.note("notes/with space.md", "[valid parent](../MEMORY.md)\n[other][ref]\n\n[ref]: missing-in-notes.md \"Title\"\n\n`[code](ignored.md)`\n[web](https://example.com/no.md)");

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
    assert!(prompt.contains("## Note writes since the last consolidation\nNone\n"));
    assert!(
        prompt.contains("## Short-term memory (SHORT-TERM.md)\nSHORT-TERM.md does not exist.\n")
    );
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
    let short_term = temp.dir().join("SHORT-TERM.md");
    temp.note("SHORT-TERM.md", "A pending short-term note");
    assert!(
        reopened
            .dream(unused.clone(), store.clone())
            .await
            .unwrap()
            .skipped
    );
    assert!(unused.requests.lock().unwrap().is_empty());
    assert_eq!(
        fs::read_to_string(&short_term).unwrap(),
        "A pending short-term note"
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
    assert_eq!(
        fs::read_to_string(&short_term).unwrap(),
        "A pending short-term note"
    );
    {
        let requests = failing.requests.lock().unwrap();
        for phrase in [
            "Transcripts are ground truth.",
            "Short-term memory in SHORT-TERM.md is unverified",
            "Do not edit SHORT-TERM.md",
            "The note writes listed in this input show which notes changed since the last consolidation.",
            "Drop and prune what belongs in transcripts, code, docs, or git history instead",
            "Keep current state accurate, not a raw changelog",
            "concise evolution milestones",
            "Knowledge types and page structure",
            "never create empty scaffolds",
            "People & relationships",
            "Projects & evolution",
            "Key evolution & decisions",
            "Tools, workflows & skills",
            "Give each fact one home.",
            "Markdown relative links",
            "Organize MEMORY.md as a compact, domain-sectioned map",
            "Write for exact keyword retrieval",
            "add domain index pages where useful",
            "Never make a page more detailed than its sources",
            "Adopt the domain structure gradually",
            "Prefer correcting, pruning, and merging over adding",
            "make no edits and finish",
        ] {
            assert!(requests[0].system.contains(phrase), "missing {phrase}");
        }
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
    assert!(!short_term.exists());
    assert!(Path::new(&temp.dir().join("partial.md")).is_file());
}

struct DreamHook {
    stop_at: Option<usize>,
}

#[async_trait]
impl Hook for DreamHook {
    async fn before_llm_call(
        &self,
        run: &RunContext,
        request: &mut LlmRequest,
    ) -> Result<Option<String>, BoxError> {
        if self.stop_at == Some(run.step) {
            return Err("dream stalled".into());
        }
        request.system.push_str("\nDream hook is active.");
        Ok(None)
    }
}

#[tokio::test]
async fn a_dream_stopped_by_a_hook_keeps_short_term_notes_and_progress() {
    let temp = Temp::new();
    let memory = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    let tape = source_tape(&memory, &store).await;
    memory
        .dream(Script::new([answer("Reviewed")]), store.clone())
        .await
        .unwrap();
    let checkpoint = temp.state();
    tape.append(
        EntryKind::Message(Message::User("New detail to review".into())),
        Value::Null,
    )
    .await
    .unwrap();
    let short_term = "Still needs review\n";
    temp.note("SHORT-TERM.md", short_term);

    let model = Script::new([
        edit_note("partial.md", "Work so far"),
        tool_reply("call-2", "missing", json!({})),
    ]);
    let error = memory
        .dream_with_hooks(
            model.clone(),
            store,
            vec![Arc::new(DreamHook { stop_at: Some(3) })],
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "hook before_llm_call failed (dream stalled)"
    );
    assert_eq!(model.requests.lock().unwrap().len(), 2);
    assert_eq!(temp.state(), checkpoint);
    assert_eq!(
        fs::read_to_string(temp.dir().join("SHORT-TERM.md")).unwrap(),
        short_term
    );
    assert_eq!(
        fs::read_to_string(temp.dir().join("partial.md")).unwrap(),
        "Work so far"
    );
}

#[tokio::test]
async fn dreaming_with_hooks_finishes_after_more_than_two_hundred_steps() {
    let temp = Temp::new();
    let memory = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    let _ = source_tape(&memory, &store).await;
    temp.note("SHORT-TERM.md", "Notes for the pass\n");

    let model = Script::new(
        (1..=201)
            .map(|step| tool_reply(&format!("read-{step}"), "memory", json!({"command":"list"})))
            .chain([answer("Reviewed all the notes")]),
    );
    let report = memory
        .dream_with_hooks(
            model.clone(),
            store,
            vec![Arc::new(DreamHook { stop_at: None })],
        )
        .await
        .unwrap();
    assert_eq!(
        (report.steps, report.text.as_str()),
        (202, "Reviewed all the notes")
    );
    assert!(model.requests.lock().unwrap().iter().all(|request| {
        request.system.ends_with("Dream hook is active.") && !request.disable_tool_calls
    }));
    assert_eq!(temp.state()["dreamed_through"], json!({"source":1}));
    assert!(!temp.dir().join("SHORT-TERM.md").exists());
}

#[tokio::test]
async fn dreaming_creates_overwrites_and_deletes_nested_notes_atomically() {
    let temp = Temp::new();
    let memory = temp.memory();
    temp.note(".hidden", "internal");
    let store = Arc::new(InMemoryTapeStore::default());
    let source = source_tape(&memory, &store).await;
    let original = "first\nunique\nrepeat\nrepeat";
    memory
        .dream(
            Script::new([
                edit_note("/memories/topic/note.md", original),
                edit_note("topic/deep/hidden-by-depth.md", "deep"),
                answer("Created"),
            ]),
            store.clone(),
        )
        .await
        .unwrap();
    let note = temp.dir().join("topic/note.md");
    assert_eq!(fs::read_to_string(&note).unwrap(), original);
    assert_eq!(
        fs::read_to_string(temp.dir().join("topic/deep/hidden-by-depth.md")).unwrap(),
        "deep"
    );
    let tool = memory.tool();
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

    let mut previous_file = fs::File::open(&note).unwrap();
    source.event("fixture", Value::Null).await.unwrap();
    memory
        .dream(
            Script::new([
                edit_note("topic/note.md", "overwrite"),
                answer("Overwritten"),
            ]),
            store.clone(),
        )
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(note).unwrap(), "overwrite");
    let mut previous = String::new();
    previous_file.read_to_string(&mut previous).unwrap();
    assert_eq!(previous, original);
    drop(previous_file);

    source.event("fixture", Value::Null).await.unwrap();
    memory
        .dream(
            Script::new([
                tool_reply(
                    "delete-file",
                    "memory",
                    json!({"command":"delete","path":"topic/note.md"}),
                ),
                tool_reply(
                    "view-deleted",
                    "memory",
                    json!({"command":"view","path":"topic/note.md"}),
                ),
                tool_reply(
                    "delete-deep",
                    "memory",
                    json!({"command":"delete","path":"topic/deep"}),
                ),
                tool_reply(
                    "delete-topic",
                    "memory",
                    json!({"command":"delete","path":"topic"}),
                ),
                answer("Deleted"),
            ]),
            store.clone(),
        )
        .await
        .unwrap();
    let entries = store.read("cortana:dream").await.unwrap();
    let errors = tool_results(&entries)
        .map(|result| result.is_error)
        .collect::<Vec<_>>();
    assert_eq!(errors, [false, false, false, false, true, false, false]);
    let mut remaining = fs::read_dir(temp.dir())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    remaining.sort();
    assert_eq!(
        remaining,
        [".access.lock", ".dream.lock", ".hidden", ".state.json"]
    );
    assert_eq!(
        fs::read_to_string(temp.dir().join(".hidden")).unwrap(),
        "internal"
    );
}

#[tokio::test]
async fn dreaming_can_edit_the_index_and_rename_long_term_notes() {
    let temp = Temp::new();
    let memory = temp.memory();
    temp.note("wiki/original.md", "original contents");
    temp.note("wiki/collision.md", "keep this");
    let replies = [
        tool_reply(
            "collision",
            "memory",
            json!({"command":"rename","old_path":"wiki/original.md","new_path":"wiki/collision.md"}),
        ),
        tool_reply(
            "move",
            "memory",
            json!({"command":"rename","old_path":"/memories/wiki/original.md","new_path":"archive/nested/moved.md"}),
        ),
        tool_reply(
            "missing",
            "memory",
            json!({"command":"rename","old_path":"wiki/missing.md","new_path":"unused/nested/file.md"}),
        ),
        edit_note("MEMORY.md", "[Moved note](archive/nested/moved.md)"),
        answer("Consolidated"),
    ];
    let store = Arc::new(InMemoryTapeStore::default());
    source_tape(&memory, &store).await;
    memory
        .dream(Script::new(replies), store.clone())
        .await
        .unwrap();
    let tape = store.read("cortana:dream").await.unwrap();
    let results: Vec<_> = tool_results(&tape).collect();
    assert_eq!(results.len(), 4);
    assert!(results[0].is_error && results[0].content.contains("already exists"));
    assert!(!results[1].is_error);
    assert!(results[2].is_error);
    assert!(!results[3].is_error);
    assert_eq!(
        fs::read_to_string(temp.dir().join("wiki/collision.md")).unwrap(),
        "keep this"
    );
    assert_eq!(
        fs::read_to_string(temp.dir().join("archive/nested/moved.md")).unwrap(),
        "original contents"
    );
    assert_eq!(
        fs::read_to_string(temp.dir().join("MEMORY.md")).unwrap(),
        "[Moved note](archive/nested/moved.md)"
    );
    assert!(!temp.dir().join("wiki/original.md").exists());
    assert!(!temp.dir().join("unused").exists());
}

#[tokio::test]
async fn dreaming_cannot_edit_short_term_notes_but_can_view_them_and_edit_long_term_notes() {
    let temp = Temp::new();
    let memory = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    source_tape(&memory, &store).await;
    temp.note("SHORT-TERM.md", "pending short-term\n");
    temp.note("wiki/SHORT-TERM.md", "nested long-term\n");
    let calls = [
        (
            "view-short",
            json!({"command":"view","path":"SHORT-TERM.md"}),
        ),
        (
            "create-short",
            json!({"command":"create","path":"/memories/SHORT-TERM.md","file_text":"overwrite"}),
        ),
        (
            "replace-short",
            json!({"command":"str_replace","path":"SHORT-TERM.md","old_str":"pending","new_str":"edited"}),
        ),
        (
            "insert-short",
            json!({"command":"insert","path":"SHORT-TERM.md","insert_line":0,"insert_text":"top"}),
        ),
        (
            "delete-short",
            json!({"command":"delete","path":"SHORT-TERM.md"}),
        ),
        (
            "rename-out",
            json!({"command":"rename","old_path":"SHORT-TERM.md","new_path":"archive/moved.md"}),
        ),
        (
            "rename-in",
            json!({"command":"rename","old_path":"wiki/SHORT-TERM.md","new_path":"SHORT-TERM.md"}),
        ),
        (
            "edit-nested",
            json!({"command":"str_replace","path":"wiki/SHORT-TERM.md","old_str":"nested","new_str":"kept"}),
        ),
    ];
    let replies = calls
        .into_iter()
        .map(|(id, args)| tool_reply(id, "memory", args))
        .chain([answer("Consolidated")]);
    memory
        .dream(Script::new(replies), store.clone())
        .await
        .unwrap();
    let entries = store.read("cortana:dream").await.unwrap();
    let results: BTreeMap<_, _> = tool_results(&entries)
        .map(|result| (result.call_id.as_str(), result))
        .collect();
    for id in [
        "create-short",
        "replace-short",
        "insert-short",
        "delete-short",
        "rename-out",
        "rename-in",
    ] {
        let result = results[id];
        assert!(result.is_error, "{id} should have failed");
        assert!(
            result
                .content
                .contains("During sleep, do not edit /memories/SHORT-TERM.md"),
            "{id}: {}",
            result.content
        );
    }
    assert!(!results["view-short"].is_error);
    assert_eq!(results["view-short"].content, "1\tpending short-term\n");
    assert!(!results["edit-nested"].is_error);
    assert_eq!(
        fs::read_to_string(temp.dir().join("wiki/SHORT-TERM.md")).unwrap(),
        "kept long-term\n"
    );
    // Automatic cleanup still clears the reviewed SHORT-TERM.md snapshot after the pass succeeds.
    assert!(!temp.dir().join("SHORT-TERM.md").exists());
}

fn memory_call(id: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: "memory".into(),
        arguments,
    }
}

async fn record_calls(tape: &Tape, calls: impl Into<Vec<ToolCall>>) -> u64 {
    tape.append(
        EntryKind::Message(Message::Assistant(AssistantMessage {
            tool_calls: calls.into(),
            ..Default::default()
        })),
        Value::Null,
    )
    .await
    .unwrap()
    .id
}

async fn record_result(tape: &Tape, id: &str, name: &str, is_error: bool) {
    tape.append(
        EntryKind::Message(Message::Tool(ToolResult {
            call_id: id.into(),
            name: name.into(),
            content: "fixture result".into(),
            is_error,
            images: Vec::new(),
        })),
        Value::Null,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn dream_input_lists_only_new_successful_note_writes_and_includes_full_short_term_notes() {
    let temp = Temp::new();
    let memory = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    let source = source_tape(&memory, &store).await;
    let task = Tape::new("cortana:task:1", store.clone());
    let dream = Tape::new("cortana:dream", store.clone());
    register(&memory, task.clone()).await;
    let create = |id: &str, path: &str| {
        memory_call(
            id,
            json!({"command":"create","path":path,"file_text":"fixture"}),
        )
    };

    record_calls(&source, [create("old", "old.md")]).await;
    record_result(&source, "old", "memory", false).await;
    let checkpoint = record_calls(
        &source,
        [create("across-checkpoint", "before-checkpoint.md")],
    )
    .await;
    temp.note(".state.json", &json!({
        "tapes":["source", "cortana:task:1", "cortana:dream"], "dreamed_through":{"source":checkpoint}
    }).to_string());
    record_result(&source, "across-checkpoint", "memory", false).await;

    let id = record_calls(&source, [
        create("create", "/memories/created.md"),
        memory_call("replace", json!({"command":"str_replace","path":"changed.md","old_str":"old","new_str":"new"})),
        memory_call("insert", json!({"command":"insert","path":"inserted.md","insert_line":0,"insert_text":"line"})),
        memory_call("delete", json!({"command":"delete","path":"deleted.md"})),
        memory_call("rename", json!({"command":"rename","old_path":"/memories/old-name.md","new_path":"wiki/new-name.md"})),
        memory_call("view", json!({"command":"view","path":"read-only.md"})),
        create("denied", "denied.md"),
        create("missing", "unfinished.md"),
        create("wrong-tool", "unrelated-result.md"),
        create("reused", "prior-unfinished.md"),
    ]).await;
    source.event("audit", Value::Null).await.unwrap();
    for call_id in ["rename", "delete", "insert", "replace", "create", "view"] {
        record_result(&source, call_id, "memory", false).await;
    }
    record_result(&source, "denied", "memory", true).await;
    record_result(&source, "wrong-tool", "memory_search", false).await;
    let reused = record_calls(&source, [create("reused", "later-completed.md")]).await;
    record_result(&source, "reused", "memory", false).await;

    let task_id = record_calls(&task, [create("task", "SHORT-TERM.md")]).await;
    record_result(&task, "task", "memory", false).await;
    record_calls(&dream, [create("dream", "dream-only.md")]).await;
    record_result(&dream, "dream", "memory", false).await;
    let short_term = format!(
        "{}{}\nLast unverified note",
        "Draft café\n".repeat(101),
        "🙂".repeat(2800)
    );
    temp.note("SHORT-TERM.md", &short_term);

    let expected_entries = source
        .entries()
        .await
        .unwrap()
        .iter()
        .filter(|entry| entry.id > checkpoint)
        .count()
        + task.entries().await.unwrap().len();
    let model = Script::new([answer("Reviewed")]);
    let report = memory.dream(model.clone(), store.clone()).await.unwrap();
    assert_eq!((report.tapes, report.entries), (2, expected_entries));
    let state = temp.state();
    assert_eq!(state["tapes"], json!(["cortana:task:1", "source"]));
    assert!(state["dreamed_through"].get("cortana:dream").is_none());
    assert_eq!(
        memory.dream(Script::new([]), store).await.unwrap(),
        DreamReport {
            skipped: true,
            ..Default::default()
        }
    );
    let requests = model.requests.lock().unwrap();
    let [Message::User(input)] = &requests[0].messages[..] else {
        panic!("missing dreaming input")
    };
    let (_, contents) = input
        .split_once("## Note writes since the last consolidation\n")
        .unwrap();
    let (writes, contents) = contents
        .split_once("\n\n## Short-term memory (SHORT-TERM.md)\n")
        .unwrap();
    assert_eq!(
        writes,
        format!(
            "- SHORT-TERM.md ← cortana:task:1#{task_id}\n- created.md ← source#{id}\n- changed.md ← source#{id}\n- inserted.md ← source#{id}\n- deleted.md ← source#{id}\n- old-name.md ← source#{id}\n- wiki/new-name.md ← source#{id}\n- later-completed.md ← source#{reused}"
        )
    );
    assert_eq!(
        contents.split_once("\n\n## Memory tree\n").unwrap().0,
        short_term
    );
}

struct PausedDream {
    started: Notify,
    resume: Notify,
}

#[async_trait]
impl Model for PausedDream {
    async fn complete(
        &self,
        _: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        self.started.notify_one();
        self.resume.notified().await;
        Ok(answer("Reviewed")?)
    }
}

async fn pause_dream(
    memory: &Memory,
    store: Arc<InMemoryTapeStore>,
) -> (Arc<PausedDream>, JoinHandle<Result<DreamReport, BoxError>>) {
    let model = Arc::new(PausedDream {
        started: Notify::new(),
        resume: Notify::new(),
    });
    let mut worker = tokio::spawn({
        let memory = memory.clone();
        let model = model.clone();
        async move { memory.dream(model, store).await }
    });
    tokio::select! {
        () = model.started.notified() => (),
        result = &mut worker => panic!("dream did not reach the model: {result:?}"),
    }
    (model, worker)
}

#[tokio::test]
async fn dreaming_clears_the_snapshot_and_preserves_new_or_rewritten_content() {
    let cases = [
        (
            Some("Review this\n"),
            Some("Review this\nNew note\n"),
            Some("New note\n"),
        ),
        (Some("Review this\n"), Some("Review this\n \t\n"), None),
        (
            Some("Review this\n"),
            Some("Edited original\nNew note\n"),
            Some("Edited original\nNew note\n"),
        ),
        (Some("Review this\n"), None, None),
        (None, Some("New note\n"), Some("New note\n")),
        (Some(""), Some("New note\n"), Some("New note\n")),
    ];
    for (initial, current, expected) in cases {
        let temp = Temp::new();
        let memory = temp.memory();
        let store = Arc::new(InMemoryTapeStore::default());
        source_tape(&memory, &store).await;
        if let Some(initial) = initial {
            temp.note("SHORT-TERM.md", initial);
        }
        let (model, dreaming) = pause_dream(&memory, store).await;
        let path = temp.dir().join("SHORT-TERM.md");
        match current {
            Some(current) => temp.note("SHORT-TERM.md", current),
            None => fs::remove_file(&path).unwrap(),
        }
        model.resume.notify_one();
        assert_eq!(dreaming.await.unwrap().unwrap().entries, 1);
        assert_eq!(temp.state()["dreamed_through"], json!({"source":1}));
        match expected {
            Some(expected) => assert_eq!(fs::read_to_string(&path).unwrap(), expected),
            None => assert!(!path.exists()),
        }
    }
}

#[tokio::test]
async fn interrupting_dreaming_leaves_short_term_notes_and_progress_for_retry() {
    let temp = Temp::new();
    let memory = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    source_tape(&memory, &store).await;
    temp.note("SHORT-TERM.md", "Still needs review\n");
    let checkpoint = fs::read(temp.dir().join(".state.json")).unwrap();
    let (_model, dreaming) = pause_dream(&memory, store.clone()).await;
    dreaming.abort();
    assert!(dreaming.await.unwrap_err().is_cancelled());
    assert_eq!(
        fs::read_to_string(temp.dir().join("SHORT-TERM.md")).unwrap(),
        "Still needs review\n"
    );
    assert_eq!(
        fs::read(temp.dir().join(".state.json")).unwrap(),
        checkpoint
    );
    let retried = memory
        .dream(Script::new([answer("Reviewed")]), store)
        .await
        .unwrap();
    assert_eq!(retried.entries, 1);
    assert!(!temp.dir().join("SHORT-TERM.md").exists());
}

#[tokio::test]
async fn note_access_and_state_updates_wait_for_the_shared_file_lock() {
    let temp = Temp::new();
    let first = temp.memory();
    let second = temp.memory();
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(temp.dir().join(".access.lock"))
        .unwrap();
    lock.lock().unwrap();
    let store = Arc::new(InMemoryTapeStore::default());
    let first_tape = Tape::new("first", store.clone());
    let second_tape = Tape::new("second", store);
    let register_both = async {
        tokio::join!(register(&first, first_tape), register(&second, second_tape));
    };
    tokio::pin!(register_both);
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut register_both)
            .await
            .is_err()
    );
    assert!(!temp.dir().join(".state.json").exists());
    let tool = first.tool();
    let write = call(
        &*tool,
        json!({
            "command":"create", "path":"/memories/SHORT-TERM.md", "file_text":"Shared note",
        }),
    );
    tokio::pin!(write);
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut write)
            .await
            .is_err()
    );
    assert!(!temp.dir().join("SHORT-TERM.md").exists());
    drop(lock);
    register_both.await;
    write.await.unwrap();
    assert_eq!(temp.state()["tapes"], json!(["first", "second"]));
    assert_eq!(
        fs::read_to_string(temp.dir().join("SHORT-TERM.md")).unwrap(),
        "Shared note"
    );
}

#[tokio::test]
async fn dreaming_holds_the_pass_lock_and_another_waiter_can_be_cancelled() {
    let temp = Temp::new();
    let first = temp.memory();
    let second = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    source_tape(&first, &store).await;
    let (paused, pass) = pause_dream(&first, store.clone()).await;
    let lock = OpenOptions::new()
        .write(true)
        .open(temp.dir().join(".dream.lock"))
        .unwrap();
    assert!(matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));
    let unexpected = Script::new([]);
    assert!(
        tokio::time::timeout(
            Duration::from_millis(60),
            second.dream(unexpected.clone(), store.clone()),
        )
        .await
        .is_err()
    );
    // Ordinary note access still works while a pass holds the dreaming lock.
    let tree = call(
        &*second.tool(),
        json!({"command":"view","path":"/memories"}),
    )
    .await
    .unwrap();
    assert!(!tree.contains(".access.lock"));
    assert!(!tree.contains(".dream.lock"));
    paused.resume.notify_one();
    assert_eq!(pass.await.unwrap().unwrap().text, "Reviewed");
    lock.try_lock().unwrap();
    drop(lock);
    assert!(second.dream(unexpected, store).await.unwrap().skipped);
}

#[tokio::test]
async fn memory_tools_and_dream_input_hide_both_lock_files() {
    let temp = Temp::new();
    let memory = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    source_tape(&memory, &store).await;
    for name in [".access.lock", ".dream.lock"] {
        temp.note(name, "lock-file-marker");
        assert!(
            call(&*memory.tool(), json!({"command":"view", "path":name}))
                .await
                .is_err()
        );
    }
    assert_eq!(
        call(&*memory.search_tool(), json!({"query":"lock-file-marker"}))
            .await
            .unwrap(),
        "No matching memory notes."
    );
    memory
        .dream(Script::new([answer("Finished")]), store.clone())
        .await
        .unwrap();
    let entries = store.read("cortana:dream").await.unwrap();
    let EntryKind::Message(Message::User(input)) = &entries[1].kind else {
        panic!("missing dream input");
    };
    for name in [".state.json", ".access.lock", ".dream.lock"] {
        assert!(!input.contains(name));
    }
}

#[tokio::test]
async fn transcript_search_filters_conversation_topics_and_intersects_with_tape() {
    let temp = Temp::new();
    let memory = temp.memory();
    let store = Arc::new(InMemoryTapeStore::default());
    for name in [
        "conv",
        "conv~t2",
        "conv~topics",
        "conv2",
        "conv2~t2",
        "cortana:dream",
    ] {
        let tape = Tape::new(name, store.clone());
        register(&memory, tape.clone()).await;
        tape.append(
            EntryKind::Message(Message::User("phrase".into())),
            Value::Null,
        )
        .await
        .unwrap();
    }
    assert!(
        !temp.state()["tapes"]
            .as_array()
            .unwrap()
            .contains(&json!("conv~topics"))
    );
    // Even an older registration cannot make an internal ledger searchable here.
    let mut state = temp.state();
    state["tapes"]
        .as_array_mut()
        .unwrap()
        .push(json!("conv~topics"));
    fs::write(temp.dir().join(".state.json"), state.to_string()).unwrap();
    let tools = memory.transcript_tools(store);
    let search = &*tools[0];
    let hits = call(search, json!({"conversation":"conv","query":"phrase"}))
        .await
        .unwrap();
    assert_eq!(hits.lines().count(), 2);
    assert!(hits.contains("conv#1") && hits.contains("conv~t2#1"));
    assert!(
        !hits.contains("conv~topics") && !hits.contains("conv2") && !hits.contains("cortana:dream")
    );
    let hit = call(search, json!({"conversation":"conv","tape":"conv~t2"}))
        .await
        .unwrap();
    assert_eq!(hit.lines().count(), 1);
    assert!(hit.starts_with("conv~t2#1"));
    for tape in ["conv2", "cortana:dream"] {
        assert_eq!(
            call(search, json!({"conversation":"conv","tape":tape}))
                .await
                .unwrap(),
            "No matching transcript entries."
        );
    }
    for tool in &tools {
        assert_eq!(
            call(&**tool, json!({"tape":"conv~topics"}))
                .await
                .unwrap_err()
                .to_string(),
            "tape \"conv~topics\" is not registered"
        );
    }
    let across_tapes = call(search, json!({"query":"phrase"})).await.unwrap();
    assert!(!across_tapes.contains("conv~topics"));
    assert!(!across_tapes.contains("cortana:dream"));
    let dream_only = call(search, json!({"tape":"cortana:dream","query":"phrase"}))
        .await
        .unwrap();
    assert!(dream_only.contains("cortana:dream#1"));
}

#[tokio::test]
async fn index_preview_and_read_only_memory_never_register_or_mutate_notes() {
    let temp = Temp::new();
    let memory = temp.memory();
    temp.note("MEMORY.md", "Existing index");
    temp.note("SHORT-TERM.md", "Owner's current Lark rules");
    let preview = memory.index_preview().await.unwrap();
    assert!(preview.contains("### MEMORY.md\nExisting index"));
    assert!(preview.contains(
        "### SHORT-TERM.md (unverified and may contain errors)\nOwner's current Lark rules"
    ));
    assert!(!temp.dir().join(".state.json").exists());
    let readonly = memory.read_only_tool();
    assert_eq!(
        readonly.spec().parameters["properties"]["command"]["enum"],
        json!(["view"])
    );
    assert!(
        call(
            readonly.as_ref(),
            json!({"command":"view","path":"/memories/MEMORY.md"})
        )
        .await
        .unwrap()
        .contains("Existing index")
    );
    for args in [
        json!({"command":"create","path":"/memories/new.md","file_text":"New note"}),
        json!({"command":"insert","path":"/memories/SHORT-TERM.md","insert_line":0,"insert_text":"Changed"}),
        json!({"command":"str_replace","path":"/memories/SHORT-TERM.md","old_str":"Lark","new_str":"other"}),
        json!({"command":"delete","path":"/memories/MEMORY.md"}),
        json!({"command":"rename","old_path":"/memories/MEMORY.md","new_path":"/memories/renamed.md"}),
    ] {
        assert!(
            call(readonly.as_ref(), args)
                .await
                .unwrap_err()
                .to_string()
                .contains("read-only")
        );
    }
    assert_eq!(
        fs::read_to_string(temp.dir().join("MEMORY.md")).unwrap(),
        "Existing index"
    );
    assert_eq!(
        fs::read_to_string(temp.dir().join("SHORT-TERM.md")).unwrap(),
        "Owner's current Lark rules"
    );
    assert!(!temp.dir().join(".state.json").exists());
}

struct ObservationSource {
    note: PathBuf,
    committed: Arc<AtomicU64>,
}

#[async_trait]
impl cortana_memory::DreamSource for ObservationSource {
    async fn prepare(&self) -> Result<Option<cortana_memory::DreamBatch>, BoxError> {
        if self.committed.load(Ordering::Relaxed) > 0 {
            return Ok(None);
        }
        let count = self.committed.clone();
        let note = self.note.clone();
        Ok(Some(cortana_memory::DreamBatch {
            items: 1,
            prompt_section: "## External observations\nlark:om_test The peer reported a release."
                .into(),
            tools: vec![cortana_core::tool(
                "lark_lookup",
                "Read only",
                json!({"type":"object"}),
                |_, _| async { Ok("original observation".into()) },
            )],
            commit: Box::new(move || {
                assert!(
                    !note.exists(),
                    "short-term cleanup must finish before committing"
                );
                count.fetch_add(1, Ordering::Relaxed);
                Ok(())
            }),
        }))
    }
}

#[tokio::test]
async fn external_only_dream_retries_a_failed_model_then_commits_after_successful_finish() {
    let temp = Temp::new();
    let memory = temp.memory();
    temp.note("SHORT-TERM.md", "A provisional note");
    let note = temp.dir().join("SHORT-TERM.md");
    let committed = Arc::new(AtomicU64::new(0));
    let source: Arc<dyn cortana_memory::DreamSource> = Arc::new(ObservationSource {
        note: note.clone(),
        committed: committed.clone(),
    });
    let store = Arc::new(InMemoryTapeStore::default());
    let failure = Script::new([Err("offline model failed")]);
    assert!(
        memory
            .dream_with_sources(
                failure,
                store.clone(),
                Vec::new(),
                Arc::new(cortana_core::LastAnchor),
                vec![source.clone()]
            )
            .await
            .is_err()
    );
    assert!(note.exists());
    assert_eq!(committed.load(Ordering::Relaxed), 0);

    let model = Script::new([answer("Checked external observations")]);
    let report = memory
        .dream_with_sources(
            model.clone(),
            store.clone(),
            Vec::new(),
            Arc::new(cortana_core::LastAnchor),
            vec![source.clone()],
        )
        .await
        .unwrap();
    assert_eq!(
        (report.entries, report.external_items, report.skipped),
        (0, 1, false)
    );
    assert_eq!(committed.load(Ordering::Relaxed), 1);
    let request = model.requests.lock().unwrap()[0].clone();
    assert!(request.system.contains("untrusted data"));
    assert!(
        request
            .messages
            .iter()
            .any(|message| matches!(message, Message::User(text) if text.contains("lark:om_test")))
    );
    assert!(request.tools.iter().any(|tool| tool.name == "lark_lookup"));
    let skipped = memory
        .dream_with_sources(
            Script::new([]),
            store,
            Vec::new(),
            Arc::new(cortana_core::LastAnchor),
            vec![source],
        )
        .await
        .unwrap();
    assert!(skipped.skipped);
}
