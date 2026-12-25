#[cfg(unix)]
use std::os::unix::fs::symlink;
use std::{path::Path, sync::atomic::AtomicUsize};

use crate::policy::ApprovalMode;
use cortana_core::{Tape, TapeEntry};
use cortana_files::{ApprovalRequest, Approver, Authorization};
use cortana_skills::SkillsConfig;

use super::*;
use crate::tool_policy::ToolPolicy;

const FILE_TOOLS: [&str; 3] = ["file_read", "file_write", "file_edit"];
const MEMORY_ADVICE: &str = "`memory` and `memory_search`";
const SKILL_READ_ADVICE: &str = "read installed skills so their integrity is verified.";
const SKILL_WRITE_ADVICE: &str = "Ask the owner to manage skills with `/skill`.";
const TRANSCRIPT_ADVICE: &str = "`transcript_search` and `transcript_read`";
const TASK_ADVICE: &str = "`task_list`, `task_create`, and `task_cancel`";
const CLAUDE_ADVICE: &str = "`claude_code_sessions` and `claude_code`";

struct FileApprover {
    calls: AtomicUsize,
    allow: bool,
}

#[async_trait]
impl Approver for FileApprover {
    async fn authorize(&self, _: &RunContext, _: &ApprovalRequest<'_>) -> Authorization {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.allow {
            Authorization::allow("owner")
        } else {
            Authorization::Deny(None)
        }
    }
}

struct AllowAll;

#[async_trait]
impl Approver for AllowAll {
    async fn authorize(&self, _: &RunContext, _: &ApprovalRequest<'_>) -> Authorization {
        Authorization::allow("allow_all")
    }
}

fn files(home: &Path, approval: ApprovalMode, owner: Arc<FileApprover>) -> Files {
    Files::new(
        FilesConfig {
            home: Some(home.to_owned()),
            images_dir: home.join("file-images"),
            ..Default::default()
        },
        if approval == ApprovalMode::Allow {
            Arc::new(AllowAll)
        } else {
            owner
        },
    )
}

struct Batch(Vec<ToolCall>);

#[async_trait]
impl Model for Batch {
    async fn complete(
        &self,
        request: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        let message = if matches!(request.messages.last(), Some(Message::User(_))) {
            AssistantMessage {
                tool_calls: self.0.clone(),
                ..Default::default()
            }
        } else {
            AssistantMessage {
                content: "Finished".into(),
                ..Default::default()
            }
        };
        Ok(LlmResponse {
            message,
            ..Default::default()
        })
    }
}

fn file_arguments(name: &str, path: Value) -> Value {
    match name {
        "file_read" => json!({"path": path}),
        "file_write" => json!({"path": path, "content": "changed"}),
        "file_edit" => json!({"path": path, "old_text": "original", "new_text": "changed"}),
        _ => panic!("expected a file tool"),
    }
}

async fn run_calls(settings: AppSettings, mut calls: Vec<ToolCall>) -> Vec<TapeEntry> {
    for (index, call) in calls.iter_mut().enumerate() {
        call.id = format!("file-{index}");
    }
    let model = Arc::new(Batch(calls));
    let store = Arc::new(InMemoryTapeStore::default());
    let app = App::new(
        model.clone(),
        model,
        store.clone(),
        Memory::open(settings.data_dir.join("memory")).unwrap(),
        settings,
    )
    .unwrap();
    assert_eq!(
        app.respond("cli", "Check paths", None, None).await.unwrap(),
        "Finished",
    );
    store.read("cli").await.unwrap()
}

fn tool_results(entries: &[TapeEntry]) -> Vec<&ToolResult> {
    entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Message(Message::Tool(result)) => Some(result),
            _ => None,
        })
        .collect()
}

fn file_audits(entries: &[TapeEntry]) -> usize {
    entries
        .iter()
        .filter(|entry| matches!(&entry.kind, EntryKind::Event { name, .. } if name == "file"))
        .count()
}

#[tokio::test]
async fn managed_paths_redirect_before_file_access_or_approval() {
    for approval in [ApprovalMode::Allow, ApprovalMode::Ask] {
        let dir = Temp::new();
        let model = Arc::new(Script::default());
        let mut settings = dir.settings(model.clone());
        let owner = Arc::new(FileApprover {
            calls: AtomicUsize::new(0),
            allow: false,
        });
        settings.files = Some(files(&dir.0, approval, owner.clone()));
        settings.skills = Skills::open(
            SkillsConfig {
                dir: dir.0.join("owner-skills"),
                records: dir.0.join("permissions/custom-records.json"),
                git: "git".into(),
            },
            model,
        )
        .unwrap();
        let data = dir.0.join("data");
        fs::create_dir_all(data.join("memory")).unwrap();
        #[cfg(unix)]
        let data_alias = dir.0.join("data-alias");
        #[cfg(unix)]
        symlink(&data, &data_alias).unwrap();
        #[cfg(windows)]
        let data_alias = data.clone();
        settings.data_dir = data_alias.clone();
        settings.live.tasks_path = dir.0.join("scheduler/tasks.json");
        let tasks_path = settings.live.tasks_path.clone();
        let codex_path = data_alias.join("codex-sessions.json");
        settings.codex = Some(
            cortana_codex::Codex::new(
                cortana_codex::CodexConfig {
                    sessions_path: codex_path.clone(),
                    ..Default::default()
                },
                Arc::new(Owners::default()),
            )
            .unwrap(),
        );
        let sessions_path = data_alias.join("claude-code-sessions.json");
        settings.claude_code = Some(
            ClaudeCode::open(
                cortana_claude_code::ClaudeCodeConfig {
                    sessions_path: sessions_path.clone(),
                    ..Default::default()
                },
                Arc::new(Owners::new(None, None)),
            )
            .unwrap(),
        );

        let note = data.join("memory/MEMORY.md");
        fs::write(&note, "original").unwrap();
        #[cfg(unix)]
        let note_alias = dir.0.join("note-link");
        #[cfg(unix)]
        symlink(&note, &note_alias).unwrap();
        let outside = data.join("ordinary.txt");
        fs::write(&outside, "original").unwrap();
        #[cfg(unix)]
        let link_out = data_alias.join("memory/link-out");
        #[cfg(unix)]
        symlink(&outside, &link_out).unwrap();
        #[cfg(unix)]
        let other_alias = dir.0.join("other-alias");
        #[cfg(unix)]
        symlink(&data, &other_alias).unwrap();
        let skill = settings.skills.dir().join("foo/SKILL.md");
        fs::create_dir(skill.parent().unwrap()).unwrap();
        fs::write(&skill, "original").unwrap();
        let records = settings.skills.records_path().to_owned();
        fs::write(&records, r#"{"version":1,"skills":[]}"#).unwrap();
        let canonical_data = data.canonicalize().unwrap();

        // Directly exercise the hook for virtual paths so a regression cannot
        // attempt a real write to /memories on a host where it exists.
        let policy = ToolPolicy::new(&settings, Default::default()).unwrap();
        let run = RunContext {
            run_id: "file-guard".into(),
            tape: Tape::new("cli", Arc::new(InMemoryTapeStore::default())),
            state: Arc::default(),
            step: 1,
        };
        #[cfg(windows)]
        {
            let mut request = call(
                "file_read",
                file_arguments("file_read", json!(r"C:\memories\note.txt")),
            );
            assert!(matches!(
                policy.before_tool_call(&run, &mut request).await.unwrap(),
                ToolDecision::Proceed
            ));
        }
        for path in ["/memories", "/memories/SHORT-TERM.md"] {
            for name in FILE_TOOLS {
                let mut call = call(name, file_arguments(name, json!(path)));
                assert!(matches!(
                    policy.before_tool_call(&run, &mut call).await.unwrap(),
                    ToolDecision::Deny(message)
                    if message.contains(MEMORY_ADVICE) && message.contains("Outside sleep, only /memories/SHORT-TERM.md can be edited.")
                ));
            }
        }

        let mut cases = Vec::new();
        for path in [
            note.clone(),
            canonical_data.join("memory"),
            #[cfg(unix)]
            note_alias,
            #[cfg(unix)]
            link_out,
            #[cfg(unix)]
            other_alias.join("memory/link-out"),
            data_alias.join("memory/../memory/MEMORY.md"),
            PathBuf::from("~/data/memory/MEMORY.md"),
        ] {
            cases.push((path, MEMORY_ADVICE, MEMORY_ADVICE));
        }
        for path in [settings.skills.dir().to_owned(), skill, records.clone()] {
            cases.push((path, SKILL_READ_ADVICE, SKILL_WRITE_ADVICE));
        }
        for name in [
            "transcripts.db",
            "transcripts.db-wal",
            "transcripts.db-shm",
            "transcripts.db-journal",
        ] {
            cases.push((
                canonical_data.join(name),
                TRANSCRIPT_ADVICE,
                TRANSCRIPT_ADVICE,
            ));
        }
        #[cfg(any(windows, target_os = "macos"))]
        if data.join("MEMORY").is_dir() {
            cases.push((
                canonical_data.join("MEMORY/memory.md"),
                MEMORY_ADVICE,
                MEMORY_ADVICE,
            ));
            cases.push((
                canonical_data.join("TRANSCRIPTS.DB-WAL"),
                TRANSCRIPT_ADVICE,
                TRANSCRIPT_ADVICE,
            ));
        }
        let lark = data.join("lark");
        fs::create_dir_all(lark.join("attachments")).unwrap();
        let lark_advice = "lark_search";
        for name in [
            "archive.db",
            "archive.db-wal",
            "archive.db-shm",
            "archive.db-journal",
        ] {
            let path = lark.join(name);
            fs::write(&path, "archive").unwrap();
            cases.push((path, lark_advice, lark_advice));
        }
        #[cfg(unix)]
        let archive_alias = dir.0.join("archive-alias");
        #[cfg(unix)]
        symlink(lark.join("archive.db"), &archive_alias).unwrap();
        #[cfg(unix)]
        cases.push((archive_alias, lark_advice, lark_advice));
        let attachment = data_alias.join("lark/attachments/image.png");
        fs::write(&attachment, "fixture").unwrap();
        let mut read = call("file_read", file_arguments("file_read", json!(attachment)));
        assert!(matches!(
            policy.before_tool_call(&run, &mut read).await.unwrap(),
            ToolDecision::Proceed
        ));
        for name in ["file_write", "file_edit"] {
            let mut write = call(name, file_arguments(name, json!(attachment)));
            assert!(
                matches!(policy.before_tool_call(&run, &mut write).await.unwrap(),
                ToolDecision::Deny(message) if message.contains("lark_show"))
            );
        }
        cases.push((tasks_path.clone(), TASK_ADVICE, TASK_ADVICE));
        for name in [
            "pending-work.json",
            "pending-work.json.lock",
            "pending-work.json.tmp",
        ] {
            cases.push((
                canonical_data.join(name),
                "pending conversation work",
                "pending conversation work",
            ));
        }
        cases.push((sessions_path.clone(), CLAUDE_ADVICE, CLAUDE_ADVICE));
        let codex_advice = "`codex_sessions` and `codex`";
        cases.push((codex_path, codex_advice, codex_advice));
        for name in [
            "codex-sessions.json.tmp",
            "codex-sessions.json.lock",
            "codex-sessions.json.flights/example.lock",
        ] {
            cases.push((canonical_data.join(name), codex_advice, codex_advice));
        }

        let mut calls = Vec::new();
        let mut expected = Vec::new();
        for (path, read_advice, write_advice) in cases {
            for name in FILE_TOOLS {
                let args = file_arguments(name, json!(path));
                expected.push((
                    name,
                    args["path"].clone(),
                    if name == "file_read" {
                        read_advice
                    } else {
                        write_advice
                    },
                ));
                calls.push(call(name, args));
            }
        }
        let entries = run_calls(settings, calls).await;
        let results = tool_results(&entries);
        assert_eq!(results.len(), expected.len(), "{approval:?}");
        for (result, (name, path, advice)) in results.into_iter().zip(expected) {
            assert_eq!(result.name, name);
            assert!(
                result.is_error && result.content.contains(advice),
                "{approval:?} {name} on {path}: {result:?}",
            );
        }
        assert_eq!(owner.calls.load(Ordering::Relaxed), 0);
        assert_eq!(file_audits(&entries), 0);
        assert_eq!(fs::read_to_string(note).unwrap(), "original");
        assert_eq!(fs::read_to_string(outside).unwrap(), "original");
        assert_eq!(
            fs::read_to_string(records).unwrap(),
            r#"{"version":1,"skills":[]}"#
        );
        assert!(!data.join("transcripts.db-wal").exists());
        assert!(!tasks_path.exists());
        assert!(!sessions_path.exists());
    }
}

#[tokio::test]
async fn file_tools_still_access_ordinary_paths_and_honor_approval() {
    let dir = Temp::new();
    let owner = Arc::new(FileApprover {
        calls: AtomicUsize::new(0),
        allow: true,
    });
    let settings = AppSettings {
        files: Some(files(&dir.0, ApprovalMode::Ask, owner.clone())),
        ..dir.settings(Arc::new(Script::default()))
    };
    let mut calls = vec![call("file_read", json!({"path": dir.0}))];
    for name in [
        "ordinary.txt",
        "config.toml",
        "mcp-resources/download.txt",
        "attachments/attached.txt",
        "memory-export/note.txt",
        "transcripts.db.backup",
    ] {
        let path = dir.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "original").unwrap();
        calls.push(call("file_read", file_arguments("file_read", json!(path))));
    }
    let sessions = dir.0.join("claude-code-sessions.json");
    calls.push(call(
        "file_write",
        file_arguments("file_write", json!(sessions)),
    ));
    let editable = dir.0.join("editable.txt");
    fs::write(&editable, "original").unwrap();
    calls.push(call(
        "file_edit",
        file_arguments("file_edit", json!(editable)),
    ));
    let count = calls.len();
    let entries = run_calls(settings, calls).await;
    let results = tool_results(&entries);
    assert_eq!(results.len(), count);
    assert!(results.iter().all(|result| !result.is_error), "{results:?}");
    assert_eq!(owner.calls.load(Ordering::Relaxed), count);
    assert_eq!(file_audits(&entries), count);
    assert_eq!(fs::read_to_string(editable).unwrap(), "changed");
    assert_eq!(fs::read_to_string(sessions).unwrap(), "changed");
}

#[tokio::test]
async fn malformed_paths_keep_file_tools_validation_errors() {
    let dir = Temp::new();
    let settings = AppSettings {
        files: Some(files(
            &dir.0,
            ApprovalMode::Allow,
            Arc::new(FileApprover {
                calls: AtomicUsize::new(0),
                allow: false,
            }),
        )),
        ..dir.settings(Arc::new(Script::default()))
    };
    #[cfg(unix)]
    let dangling = dir.0.join("dangling");
    #[cfg(unix)]
    symlink(dir.0.join("missing"), &dangling).unwrap();
    let mut calls = Vec::new();
    let mut errors = Vec::new();
    for name in FILE_TOOLS {
        let invalid = format!("Invalid {name} arguments");
        for (path, message) in [
            (None, invalid.as_str()),
            (Some(json!(42)), invalid.as_str()),
            (Some(json!("relative")), "Expected an absolute path"),
            (
                Some(json!("nul\0byte")),
                "path must be nonempty and cannot contain NUL bytes.",
            ),
            #[cfg(unix)]
            (Some(json!(dangling)), "Could not resolve the file path"),
        ] {
            let missing = path.is_none();
            let mut args = file_arguments(name, path.unwrap_or_default());
            if missing {
                args.as_object_mut().unwrap().remove("path");
            }
            calls.push(call(name, args));
            errors.push(message.to_owned());
        }
    }
    let entries = run_calls(settings, calls).await;
    let results = tool_results(&entries);
    assert_eq!(results.len(), errors.len());
    for (result, message) in results.into_iter().zip(errors) {
        assert!(
            result.is_error && result.content.contains(&message),
            "{result:?}"
        );
    }
}
