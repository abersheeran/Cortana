//! Unit, stubbed-integration, and real-LayerFS verification tests.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command as StdCommand,
    sync::Arc,
};

use cortana_claude_code::{
    Approval as ClaudeApproval, Approver as ClaudeApprover, ClaudeCode, ClaudeCodeConfig,
    OwnerWait as ClaudeOwnerWait, Permission as ClaudePermission, Question as ClaudeQuestion,
    SessionInfo as ClaudeSessionInfo,
};
use cortana_codex::{
    Approval as CodexApproval, Approver as CodexApprover, Codex, CodexConfig,
    OwnerWait as CodexOwnerWait, Permission as CodexPermission, Question as CodexQuestion,
    SessionInfo as CodexSessionInfo,
};
use cortana_core::{
    BoxError, Delta, Hook, InMemoryTapeStore, LlmRequest, LlmResponse, Model, RunContext, Tape,
    TapeStore, ToolCall, ToolContext, ToolDecision, ToolResult,
};
use serde_json::{Map, Value, json};

use crate::{
    app::AppSettings,
    claude_prompts::Owners,
    code_agents::{CodeAgentDispatcher, CodeAgentId},
    config::Config,
    desktop,
    policy::{ApprovalMode, LocalPolicy},
    test_support::{Temp, local_policy},
    tool_policy::ToolPolicy,
};

#[cfg(unix)]
use super::stage::validate_import_source;
use super::{
    LayerfsConfig, LayerfsManager,
    deliver::{
        ConflictKind, PlannedOp, apply_delivery_ops, create_delivery_backup,
        rollback_pending_delivery,
    },
    stage::{IgnoreMatcher, inspect_manifest_entry, stage_source},
    store::{Ledger, WorkspaceState},
    validate_mount_root,
};

struct NoopModel;
#[async_trait::async_trait]
impl Model for NoopModel {
    async fn complete(
        &self,
        _: &LlmRequest,
        _: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<LlmResponse, BoxError> {
        Ok(LlmResponse::default())
    }
}

struct NoopClaudeApprover;
#[async_trait::async_trait]
impl ClaudeApprover for NoopClaudeApprover {
    async fn approve(
        &self,
        _: &cortana_core::ToolContext,
        _: &ClaudeSessionInfo,
        _: &ClaudePermission,
        _: &mut ClaudeOwnerWait,
    ) -> ClaudeApproval {
        ClaudeApproval::Allow
    }
    async fn answer(
        &self,
        _: &cortana_core::ToolContext,
        _: &ClaudeSessionInfo,
        _: &ClaudeQuestion,
        _: &mut ClaudeOwnerWait,
    ) -> Option<String> {
        None
    }
}

struct NoopCodexApprover;
#[async_trait::async_trait]
impl CodexApprover for NoopCodexApprover {
    async fn approve(
        &self,
        _: &cortana_core::ToolContext,
        _: &CodexSessionInfo,
        _: &CodexPermission,
        _: &mut CodexOwnerWait,
    ) -> CodexApproval {
        CodexApproval::Allow
    }
    async fn answer(
        &self,
        _: &cortana_core::ToolContext,
        _: &CodexSessionInfo,
        _: &CodexQuestion,
        _: &mut CodexOwnerWait,
    ) -> Option<String> {
        None
    }
}

fn task_run_context(store: Arc<dyn TapeStore>) -> RunContext {
    let mut state = Map::new();
    state.insert(cortana_live::TASK_ID.into(), json!(1));
    state.insert(cortana_live::ORIGIN.into(), json!("desktop"));
    state.insert(cortana_live::THREAD.into(), json!("desktop"));
    RunContext {
        run_id: "run-layerfs-test".into(),
        tape: Tape::new(cortana_live::task_tape(1), store),
        state: Arc::new(state),
        step: 1,
    }
}

fn make_bypass_manager(root: &Path, command: PathBuf, enabled: bool) -> LayerfsManager {
    let data_dir = root.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let mount_root = root.join("mounts");
    let cfg = LayerfsConfig {
        enabled,
        command,
        root: data_dir.join("layerfs").join("store"),
        mount_root,
    };
    let mut policy: LocalPolicy = local_policy(root);
    policy.bypass = true;
    policy.file_mode = ApprovalMode::Allow;
    let owners = Arc::new(Owners::default().with_bypass(true));
    LayerfsManager::new(cfg, &data_dir, policy, owners)
}

fn make_app_settings(root: &Path, layerfs: Option<LayerfsManager>) -> AppSettings {
    let data_dir = root.join("data");
    fs::create_dir_all(&data_dir).unwrap();
    let claude = ClaudeCode::open(
        ClaudeCodeConfig {
            command: "claude".into(),
            args: Vec::new(),
            sessions_path: data_dir.join("claude-code-sessions.json"),
        },
        Arc::new(NoopClaudeApprover),
    )
    .unwrap();
    let codex = Codex::new(
        CodexConfig {
            command: "codex".into(),
            args: Vec::new(),
            sessions_path: data_dir.join("codex-sessions.json"),
        },
        Arc::new(NoopCodexApprover),
    )
    .unwrap();
    AppSettings {
        data_dir: data_dir.clone(),
        context_tokens: 64_000,
        compact_model: Arc::new(NoopModel),
        compact_timeout: std::time::Duration::from_secs(5),
        max_steps: None,
        persona: String::new(),
        live: cortana_live::LiveConfig {
            tasks_path: data_dir.join("tasks.json"),
            offset: cortana_live::UtcOffset::default(),
            idle: std::time::Duration::ZERO,
            retry: cortana_live::TaskRetryPolicy::default(),
        },
        configured_default: Some(CodeAgentId::ClaudeCode),
        claude_code: Some(claude),
        shell_approval: None,
        claude_code_approval: Some(crate::config::ClaudeCodeApproval::Auto),
        codex: Some(codex),
        codex_approval: Some(crate::config::ClaudeCodeApproval::Auto),
        dsh: Some(
            cortana_codex::SessionAgent::deepseek_harness(
                cortana_codex::AgentConfig {
                    command: "dsh".into(),
                    args: Vec::new(),
                    sessions_path: data_dir.join("dsh-sessions.json"),
                },
                Arc::new(NoopCodexApprover),
            )
            .unwrap(),
        ),
        dsh_approval: Some(crate::config::ClaudeCodeApproval::Ask),
        layerfs,
        files: None,
        file_delivery: None,
        shell: None,
        mcp: None,
        skills: cortana_skills::Skills::open(
            cortana_skills::SkillsConfig {
                dir: root.join("skills"),
                records: root.join("skills.json"),
                git: "git".into(),
            },
            Arc::new(NoopModel),
        )
        .unwrap(),
        home: Some(root.to_path_buf()),
        ask: None,
    }
}

#[test]
fn config_defaults_layerfs_off_validates_mount_root_and_roundtrips_settings_edits() {
    let dir = Temp::new();
    let cfg_path = dir.0.join("config.toml");
    let base_toml = "# keep header comment\n\n[model]\nname = \"gpt-5.4\"\n";
    fs::write(&cfg_path, base_toml).unwrap();

    let cfg = Config::parse_at(base_toml, &cfg_path, false).unwrap();
    assert!(!cfg.layerfs.enabled);
    assert_eq!(cfg.layerfs.command, PathBuf::from("layerfs"));

    // Desktop status always includes features.code_agent.layerfs and never leaks command path.
    let status = desktop::status(&cfg_path, &cfg).unwrap();
    let layerfs_feat = &status["features"]["code_agent"]["layerfs"];
    assert_eq!(layerfs_feat["enabled"], json!(false));
    assert!(layerfs_feat.get("command").is_none());
    assert!(layerfs_feat["platform_supported"].is_boolean());

    // Mount root inside data_dir must be rejected.
    let inside = dir.0.join("data/mounts");
    let err = validate_mount_root(
        &inside,
        &dir.0.join("data"),
        &cfg_path,
        &cfg.local_policy.paths,
    )
    .unwrap_err();
    assert!(err.contains("outside data_dir"), "unexpected err: {err}");

    // Explicit enabled config parses cleanly when mount_root is outside data_dir.
    let mount_parent = Temp::new();
    let custom_mount = mount_parent.0.join("ext-mounts");
    let enabled_cfg = Config::parse_at(
        &format!(
            r#"
[model]
name = "gpt-5.4"

[code_agent.layerfs]
enabled = true
command = "/usr/local/bin/layerfs"
mount_root = {}
"#,
            json!(custom_mount)
        ),
        &cfg_path,
        false,
    )
    .unwrap();
    assert!(enabled_cfg.layerfs.enabled);
    assert_eq!(
        enabled_cfg.layerfs.command,
        PathBuf::from("/usr/local/bin/layerfs")
    );
    assert_eq!(enabled_cfg.layerfs.mount_root, custom_mount);
}

struct AllowFilesApprover;
#[async_trait::async_trait]
impl cortana_files::Approver for AllowFilesApprover {
    async fn authorize(
        &self,
        _: &RunContext,
        _: &cortana_files::ApprovalRequest<'_>,
    ) -> cortana_files::Authorization {
        cortana_files::Authorization::allow("test")
    }
}

#[tokio::test]
async fn file_tool_guard_protects_layerfs_ledger_and_store() {
    let dir = Temp::new();
    let mut settings = make_app_settings(&dir.0, None);
    let data_dir = settings.data_dir.clone();
    settings.files = Some(cortana_files::Files::new(
        cortana_files::FilesConfig {
            home: Some(dir.0.clone()),
            images_dir: data_dir.join("file-images"),
            ..Default::default()
        },
        Arc::new(AllowFilesApprover),
    ));
    fs::create_dir_all(data_dir.join("layerfs/store")).unwrap();
    let ledger = data_dir.join("layerfs-workspaces.json");
    let store_file = data_dir.join("layerfs/store/meta.db");
    fs::write(&ledger, "{}").unwrap();
    fs::write(&store_file, "db").unwrap();

    let policy_hook =
        ToolPolicy::new(&settings, crate::code_agents::CodeAgentPolicy::default()).unwrap();
    let store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let run = task_run_context(store);

    for target in [&ledger, &store_file] {
        let mut call = ToolCall {
            id: "guard-1".into(),
            name: "file_read".into(),
            arguments: json!({"path": target}),
        };
        match policy_hook.before_tool_call(&run, &mut call).await.unwrap() {
            ToolDecision::Deny(msg) => {
                assert!(
                    msg.contains("layerfs_workspace"),
                    "unexpected guard msg: {msg}"
                );
            }
            other => panic!(
                "expected FileToolGuard Deny for {}, got {other:?}",
                target.display()
            ),
        }
    }
}

#[test]
fn gitignore_matcher_handles_dirs_wildcards_and_negation() {
    let mut matcher = IgnoreMatcher::default();
    matcher.add_rules(
        "",
        "\
# comment
target/
*.tmp
!keep.tmp
/root-only.log
sub/*.bin
",
    );
    assert!(matcher.is_ignored("target", true));
    assert!(matcher.is_ignored("target/debug/app", false));
    assert!(matcher.is_ignored("a/b/foo.tmp", false));
    assert!(!matcher.is_ignored("keep.tmp", false));
    assert!(matcher.is_ignored("root-only.log", false));
    assert!(!matcher.is_ignored("nested/root-only.log", false));
    assert!(matcher.is_ignored("sub/cache.bin", false));
    assert!(!matcher.is_ignored("other/cache.bin", false));
}

#[test]
fn stage_source_filters_credentials_gitignore_sockets_and_escaping_symlinks() {
    let dir = Temp::new();
    let repo = dir.0.join("repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(repo.join("target/debug")).unwrap();
    fs::create_dir_all(repo.join(".git/hooks")).unwrap();
    fs::create_dir_all(repo.join(".claude")).unwrap();
    fs::create_dir_all(repo.join(".codex")).unwrap();

    fs::write(repo.join(".gitignore"), "target/\n*.ignored\n").unwrap();
    fs::write(repo.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(repo.join(".env.example"), "API_URL=https://example.com\n").unwrap();
    // Sensitive credentials (must be excluded even if not in .gitignore).
    fs::write(repo.join(".env"), "SECRET=super-secret-token\n").unwrap();
    fs::write(repo.join(".env.local"), "TOKEN=abc\n").unwrap();
    fs::write(repo.join("private.pem"), "-----BEGIN PRIVATE KEY-----\n").unwrap();
    fs::write(repo.join("credentials.json"), "{\"key\":\"x\"}\n").unwrap();
    fs::write(repo.join(".claude/settings.local.json"), "{}\n").unwrap();
    fs::write(repo.join(".codex/config.toml"), "model = \"x\"\n").unwrap();
    // Git hooks & raw config with remote credential must be stripped.
    fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        repo.join(".git/config"),
        "[remote \"origin\"]\n\turl = https://user:secret_tok@example.com/r.git\n",
    )
    .unwrap();
    fs::write(repo.join(".git/hooks/pre-commit"), "#!/bin/sh\necho hi\n").unwrap();
    // Ignored artifacts.
    fs::write(repo.join("target/debug/bin"), "huge-build-output").unwrap();
    fs::write(repo.join("notes.ignored"), "skip me").unwrap();

    // Outside file for escaping symlink test.
    let outside = dir.0.join("outside.txt");
    fs::write(&outside, "outside-secret").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::{fs::symlink, net::UnixListener};
        symlink("../outside.txt", repo.join("escape-link")).unwrap();
        symlink("src/main.rs", repo.join("safe-link")).unwrap();
        let _sock = UnixListener::bind(repo.join("daemon.sock")).unwrap();
    }

    let staging = dir.0.join("staging");
    let paths = local_policy(&dir.0).paths;
    let staged = stage_source(&repo, &staging, &paths, &[], false).unwrap();

    assert!(staging.join("src/main.rs").exists());
    assert!(staging.join(".env.example").exists());
    assert!(staged.manifest.contains_key("src/main.rs"));
    assert!(staged.manifest.contains_key(".env.example"));

    // All credentials, git hooks, ignored files, sockets, escaping links MUST be absent.
    for forbidden in [
        ".env",
        ".env.local",
        "private.pem",
        "credentials.json",
        ".claude/settings.local.json",
        ".codex/config.toml",
        ".git/hooks/pre-commit",
        "target/debug/bin",
        "notes.ignored",
        "escape-link",
        "daemon.sock",
    ] {
        assert!(
            !staging.join(forbidden).exists(),
            "sensitive/ignored entry leaked into staging: {forbidden}"
        );
    }

    // Sanitized .git/config must exist with zero remote token.
    let git_cfg = fs::read_to_string(staging.join(".git/config")).unwrap();
    assert!(!git_cfg.contains("secret_tok"));
    assert!(git_cfg.contains("repositoryformatversion = 0"));

    #[cfg(unix)]
    {
        assert!(fs::symlink_metadata(staging.join("safe-link")).is_ok());
        assert!(staged.manifest.contains_key("safe-link"));
    }
}

#[tokio::test]
async fn toggle_off_restores_original_code_agent_flow() {
    let dir = Temp::new();
    let repo = dir.0.join("repo");
    fs::create_dir_all(&repo).unwrap();

    // Even with a nonexistent layerfs binary, disabled LayerFS leaves original flow untouched.
    let manager = make_bypass_manager(&dir.0, dir.0.join("missing/layerfs"), false);
    assert!(!manager.enabled());
    assert!(manager.tools().is_empty());

    let store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let settings = make_app_settings(&dir.0, Some(manager));
    let dispatcher = CodeAgentDispatcher::new(&settings, store.clone(), settings.layerfs.clone());
    assert!(
        !dispatcher
            .tools()
            .iter()
            .any(|t| t.spec().name == "layerfs_workspace")
    );

    let run = task_run_context(store);
    let mut call = ToolCall {
        id: "off-1".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "work", "cwd": repo, "title": "off"}),
    };
    assert_eq!(
        dispatcher.before_tool_call(&run, &mut call).await.unwrap(),
        ToolDecision::Proceed
    );
    assert_eq!(PathBuf::from(call.arguments["cwd"].as_str().unwrap()), repo);
}

#[tokio::test]
async fn missing_layerfs_binary_denies_both_agents_without_silent_fallback() {
    let dir = Temp::new();
    let repo = dir.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("app.txt"), "original").unwrap();

    let manager = make_bypass_manager(&dir.0, dir.0.join("does-not-exist/layerfs"), true);
    let store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let settings = make_app_settings(&dir.0, Some(manager));
    let dispatcher = CodeAgentDispatcher::new(&settings, store.clone(), settings.layerfs.clone());
    assert!(
        dispatcher
            .tools()
            .iter()
            .any(|t| t.spec().name == "layerfs_workspace")
    );

    let run = task_run_context(store.clone());

    // Claude Code call must be denied explicitly and cwd must NOT silently fall back.
    let mut claude_call = ToolCall {
        id: "call-1".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "edit app.txt", "cwd": repo, "title": "test"}),
    };
    match dispatcher
        .before_tool_call(&run, &mut claude_call)
        .await
        .unwrap()
    {
        ToolDecision::Deny(msg) => {
            assert!(
                msg.contains("已阻止直接操作原目录"),
                "expected explicit no-fallback denial, got: {msg}"
            );
        }
        other => panic!("expected Deny for missing layerfs on claude_code, got {other:?}"),
    }

    // Codex call (explicitly requested in owner tape) must also be denied explicitly.
    let codex_store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let codex_run = task_run_context(codex_store);
    codex_run
        .tape
        .append(
            cortana_core::EntryKind::Message(cortana_core::Message::User("请用 Codex 修复".into())),
            Value::Null,
        )
        .await
        .unwrap();
    let mut codex_call = ToolCall {
        id: "call-2".into(),
        name: "codex".into(),
        arguments: json!({"prompt": "edit app.txt", "cwd": repo, "title": "test"}),
    };
    match dispatcher
        .before_tool_call(&codex_run, &mut codex_call)
        .await
        .unwrap()
    {
        ToolDecision::Deny(msg) => {
            assert!(
                msg.contains("已阻止直接操作原目录"),
                "expected explicit no-fallback denial for codex, got {msg}"
            );
        }
        other => panic!("expected Deny for missing layerfs on codex, got {other:?}"),
    }
}

#[tokio::test]
async fn harness_respects_layerfs_availability_and_protects_saved_mounts() {
    let dir = Temp::new();
    let repo = dir.0.join("repo");
    let mount = dir.0.join("mounts/work");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&mount).unwrap();
    let store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let run = task_run_context(store.clone());
    run.tape
        .append(
            cortana_core::EntryKind::Message(cortana_core::Message::User(
                "请用 DeepSeek Harness 修复".into(),
            )),
            Value::Null,
        )
        .await
        .unwrap();
    let dispatcher = |enabled| {
        let manager = make_bypass_manager(&dir.0, dir.0.join("missing/layerfs"), enabled);
        let settings = make_app_settings(&dir.0, Some(manager));
        CodeAgentDispatcher::new(&settings, store.clone(), settings.layerfs.clone())
    };
    let mut call = ToolCall {
        id: "dsh-start".into(),
        name: "dsh".into(),
        arguments: json!({"prompt": "review", "title": "DSH", "cwd": repo}),
    };
    let on = dispatcher(true);
    let decision = on.before_tool_call(&run, &mut call).await.unwrap();
    assert!(
        matches!(decision, ToolDecision::Deny(ref msg) if msg.contains("已阻止直接操作原目录")),
        "{decision:?}"
    );
    assert_eq!(call.arguments["cwd"], json!(repo));

    // Simulate a restart with a recorded ACP session, without needing LayerFS or DSH installed.
    let ledger = json!({
        "projects": [{"id":"proj", "layerfs_project":"store/proj", "source_root":repo,
            "created_at":1, "base_commit":"base"}],
        "workspaces": [{"id":"ws", "project_id":"proj", "mount_name":"work",
            "layerfs_workspace":"host:work", "branch":"work", "mount_path":mount,
            "base_commit":"base", "last_commit":"head", "state":"active","created_at":1,"updated_at":2,
            "sessions":[{"agent":"dsh","session_id":"acp-id","bound_at":1}]}]
    });
    fs::write(
        dir.0.join("data/layerfs-workspaces.json"),
        ledger.to_string(),
    )
    .unwrap();
    write_test_session_file(
        &dir.0.join("data/dsh-sessions.json"),
        &[("acp-id", "DSH", &mount, 2)],
    );
    let off = dispatcher(false);
    assert_eq!(
        off.before_tool_call(&run, &mut call).await.unwrap(),
        ToolDecision::Proceed
    );
    assert_eq!(call.arguments["cwd"], json!(repo));
    let lookup = off
        .tools()
        .into_iter()
        .find(|t| t.spec().name == "dsh_sessions")
        .unwrap();
    let ctx = ToolContext {
        run: run.clone(),
        call: ToolCall {
            id: "dsh-list".into(),
            name: "dsh_sessions".into(),
            arguments: json!({"cwd": repo}),
        },
    };
    let items: Vec<Value> =
        serde_json::from_str(&lookup.call(&ctx, ctx.call.arguments.clone()).await.unwrap())
            .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], "acp-id");
    assert_eq!(items[0]["layerfs_workspace"], "ws");
    assert_eq!(items[0]["source_root"], json!(repo));
    let detail: Value = serde_json::from_str(
        &lookup
            .call(&ctx, json!({"session": "acp-id"}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(detail["layerfs_mount_path"], json!(mount));
    for args in [
        json!({"session": "acp-id", "prompt": "continue"}),
        json!({"cwd": mount, "title": "DSH", "prompt": "review"}),
    ] {
        call.arguments = args;
        let decision = off.before_tool_call(&run, &mut call).await.unwrap();
        assert!(
            matches!(decision, ToolDecision::Deny(ref msg) if msg.contains("LayerFS")),
            "{decision:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn stubbed_cli_verifies_code_agent_routing_resume_and_unbound_denial() {
    use std::os::unix::fs::PermissionsExt;

    let dir = Temp::new();
    let repo = dir.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("hello.txt"), "hi\n").unwrap();

    // Minimal deterministic stub layerfs binary for offline routing/resume/checkpoint unit test.
    let stub = dir.0.join("fake-layerfs.sh");
    fs::write(
        &stub,
        r#"#!/bin/sh
set -eu
for arg in "$@"; do
  case "$arg" in
    --version) echo "layerfs 2.0.1"; exit 0 ;;
  esac
done
while [ $# -gt 0 ]; do
  case "$1" in
    --json|--detail) shift ;;
    --caller) shift 2 ;;
    *) break ;;
  esac
done
sub1="${1:-}"; sub2="${2:-}"
case "$sub1:$sub2" in
  home:init) echo '{"home":"/tmp/stub"}' ;;
  store:create) echo '{"ok":true}' ;;
  project:init) echo '{"commit":"c-init"}' ;;
  branch:fork) echo '{"commit":"c-fork"}' ;;
  branch:get) echo '{"commit":"c-head"}' ;;
  workspace:mount)
    mount_path=""
    ws_name="ws"
    prev=""
    for a in "$@"; do
      if [ "$prev" = "--path" ]; then mount_path="$a"; fi
      if [ "$prev" = "--name" ]; then ws_name="$a"; fi
      prev="$a"
    done
    mkdir -p "$mount_path"
    echo "hi" > "$mount_path/hello.txt"
    printf '{"workspace":"host:%s","path":"%s","branch":"b","commit":"c-init"}\n' "$ws_name" "$mount_path"
    ;;
  workspace:doctor) echo '{"workspace":"host:ws","status":"ok"}' ;;
  workspace:status) echo '{"changes":[{"path":"/hello.txt","change":"modified","type":"file"}],"changes_count":null,"state":"ready","branch_moved":false,"commit":"c-init","branch_head":"c-init"}' ;;
  workspace:commit) echo '{"commit":"c-auto-1","unchanged":false}' ;;
  workspace:unmount|branch:remove|project:delete) echo '{"ok":true}' ;;
  *) echo '{"ok":true}' ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

    let manager = make_bypass_manager(&dir.0, stub, true);
    let store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let settings = make_app_settings(&dir.0, Some(manager.clone()));
    let dispatcher = CodeAgentDispatcher::new(&settings, store.clone(), Some(manager.clone()));

    let run = task_run_context(store);

    // 1. Claude Code new session rewrites cwd from source repo to isolated mount path.
    let mut cc_call = ToolCall {
        id: "stub-cc-1".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "edit", "cwd": repo, "title": "stub-cc"}),
    };
    assert_eq!(
        dispatcher
            .before_tool_call(&run, &mut cc_call)
            .await
            .unwrap(),
        ToolDecision::Proceed
    );
    let cc_mount = PathBuf::from(cc_call.arguments["cwd"].as_str().unwrap());
    assert_ne!(cc_mount, repo);
    assert!(cc_mount.starts_with(dir.0.join("mounts")));

    // after_tool_call binds session + runs durability auto-checkpoint commit.
    dispatcher
        .after_tool_call(
            &run,
            &cc_call,
            &ToolResult {
                call_id: "stub-cc-1".into(),
                name: "claude_code".into(),
                content: json!({"session": "cc-stub-1", "cwd": cc_mount}).to_string(),
                is_error: false,
                images: Vec::new(),
            },
        )
        .await
        .unwrap();

    let ledger = Ledger::load(&dir.0.join("data/layerfs-workspaces.json")).unwrap();
    let ws = ledger
        .find_workspace_for_session(CodeAgentId::ClaudeCode, "cc-stub-1")
        .unwrap();
    assert_eq!(ws.last_commit, "c-auto-1");
    assert!(ws.snapshots.iter().any(|s| s.auto));

    // 2. Resume bound Claude Code session succeeds.
    let mut cc_resume = ToolCall {
        id: "stub-cc-2".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "continue", "session": "cc-stub-1"}),
    };
    assert_eq!(
        dispatcher
            .before_tool_call(&run, &mut cc_resume)
            .await
            .unwrap(),
        ToolDecision::Proceed
    );

    // 3. Codex new session also rewrites cwd into its own isolated mount path.
    let codex_store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let codex_run = task_run_context(codex_store);
    codex_run
        .tape
        .append(
            cortana_core::EntryKind::Message(cortana_core::Message::User("用 Codex 试试".into())),
            Value::Null,
        )
        .await
        .unwrap();
    let mut cx_call = ToolCall {
        id: "stub-cx-1".into(),
        name: "codex".into(),
        arguments: json!({"prompt": "edit", "cwd": repo, "title": "stub-cx"}),
    };
    assert_eq!(
        dispatcher
            .before_tool_call(&codex_run, &mut cx_call)
            .await
            .unwrap(),
        ToolDecision::Proceed
    );
    let cx_mount = PathBuf::from(cx_call.arguments["cwd"].as_str().unwrap());
    assert_ne!(cx_mount, repo);
    assert_ne!(cx_mount, cc_mount);

    // DSH uses the same isolated turn, busy lease, checkpoint and resume path.
    let mut dsh_settings = make_app_settings(&dir.0, Some(manager.clone()));
    dsh_settings.configured_default = Some(CodeAgentId::Dsh);
    let dsh = CodeAgentDispatcher::new(
        &dsh_settings,
        Arc::new(InMemoryTapeStore::default()),
        Some(manager.clone()),
    );
    let mut start = ToolCall {
        id: "stub-dsh-1".into(),
        name: "dsh".into(),
        arguments: json!({"prompt": "edit", "cwd": repo, "title": "DSH"}),
    };
    assert_eq!(
        dsh.before_tool_call(&run, &mut start).await.unwrap(),
        ToolDecision::Proceed
    );
    let mount = PathBuf::from(start.arguments["cwd"].as_str().unwrap());
    assert!(mount.starts_with(dir.0.join("mounts")));
    assert_ne!(mount, cx_mount);
    assert_ne!(mount, cc_mount);
    let meta = manager
        .session_metadata(CodeAgentId::Dsh, "acp-stub", Some(&mount))
        .unwrap();
    assert!(manager.is_busy(&meta.workspace_id));
    dsh.after_tool_call(
        &run,
        &start,
        &ToolResult {
            name: "dsh".into(),
            call_id: start.id.clone(),
            content: json!({"session": "acp-stub"}).to_string(),
            is_error: false,
            images: Vec::new(),
        },
    )
    .await
    .unwrap();
    assert!(!manager.is_busy(&meta.workspace_id));
    let ledger = Ledger::load(&dir.0.join("data/layerfs-workspaces.json")).unwrap();
    let bound = ledger
        .find_workspace_for_session(CodeAgentId::Dsh, "acp-stub")
        .unwrap();
    assert_eq!(bound.mount_path, mount);
    assert!(bound.snapshots.iter().any(|s| s.auto));
    let mut resume = ToolCall {
        id: "stub-dsh-2".into(),
        name: "dsh".into(),
        arguments: json!({"session": "acp-stub", "prompt": "continue"}),
    };
    assert_eq!(
        dsh.before_tool_call(&run, &mut resume).await.unwrap(),
        ToolDecision::Proceed
    );
    assert!(manager.is_busy(&meta.workspace_id));

    // 4. Unbound pre-LayerFS session is strictly refused.
    let mut legacy = ToolCall {
        id: "stub-legacy".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "continue old", "session": "pre-layerfs-99"}),
    };
    match dispatcher
        .before_tool_call(&run, &mut legacy)
        .await
        .unwrap()
    {
        ToolDecision::Deny(msg) => assert!(msg.contains("未绑定任何受管 LayerFS 工作区"), "{msg}"),
        other => panic!("expected Deny for unbound session, got {other:?}"),
    }
}

#[test]
fn delivery_backup_and_rollback_restore_source_on_failure() {
    let dir = Temp::new();
    let source = dir.0.join("source");
    let export = dir.0.join("export");
    let backup = dir.0.join("backup");
    fs::create_dir_all(&source).unwrap();
    fs::create_dir_all(&export).unwrap();

    fs::write(source.join("a.txt"), "before-a").unwrap();
    fs::write(source.join("b.txt"), "before-b").unwrap();
    fs::write(export.join("a.txt"), "after-a").unwrap();
    fs::write(export.join("c.txt"), "new-c").unwrap();

    let a_before = inspect_manifest_entry(&source.join("a.txt")).unwrap();
    let b_before = inspect_manifest_entry(&source.join("b.txt")).unwrap();
    let a_after = inspect_manifest_entry(&export.join("a.txt"))
        .unwrap()
        .unwrap();
    let c_after = inspect_manifest_entry(&export.join("c.txt"))
        .unwrap()
        .unwrap();

    // Simulate a TOCTOU conflict on `b.txt` modified concurrently after plan.
    let ops = vec![
        PlannedOp::Write {
            rel_path: "a.txt".into(),
            change: "modified".into(),
            exported_path: export.join("a.txt"),
            expected_source: a_before,
            workspace_entry: a_after,
        },
        PlannedOp::Write {
            rel_path: "c.txt".into(),
            change: "added".into(),
            exported_path: export.join("c.txt"),
            expected_source: None,
            workspace_entry: c_after,
        },
        PlannedOp::Delete {
            rel_path: "b.txt".into(),
            expected_source: b_before,
        },
    ];

    let pending =
        create_delivery_backup("tx-1", "ws-1", &source, "commit-1", &backup, &ops).unwrap();
    fs::write(source.join("b.txt"), "concurrent-edit-by-someone-else").unwrap();

    let paths = local_policy(&dir.0).paths;
    let err = apply_delivery_ops(&source, &ops, &paths, &pending).unwrap_err();
    assert!(
        err.to_string().contains("并发改动"),
        "unexpected err: {err}"
    );

    // `a.txt` rolled back to `before-a`, `c.txt` removed, `b.txt` preserved.
    assert_eq!(
        fs::read_to_string(source.join("a.txt")).unwrap(),
        "before-a"
    );
    assert!(!source.join("c.txt").exists());
    assert!(source.join("b.txt").exists());

    // Explicit `rollback_pending_delivery` after simulated mid-delivery crash where `a.txt` was
    // atomically written (`after-a`) before crashing: cleanly restored to `before-a`.
    let backup2 = dir.0.join("backup2");
    fs::write(source.join("a.txt"), "before-a").unwrap();
    let ops2 = vec![PlannedOp::Write {
        rel_path: "a.txt".into(),
        change: "modified".into(),
        exported_path: export.join("a.txt"),
        expected_source: inspect_manifest_entry(&source.join("a.txt")).unwrap(),
        workspace_entry: inspect_manifest_entry(&export.join("a.txt"))
            .unwrap()
            .unwrap(),
    }];
    let pending2 =
        create_delivery_backup("tx-2", "ws-1", &source, "commit-2", &backup2, &ops2).unwrap();
    fs::write(source.join("a.txt"), "after-a").unwrap();
    let report2 = rollback_pending_delivery(&pending2).unwrap();
    assert_eq!(report2.restored, vec!["a.txt".to_owned()]);
    assert!(report2.preserved_third_party.is_empty());
    assert_eq!(
        fs::read_to_string(source.join("a.txt")).unwrap(),
        "before-a"
    );
    assert!(!backup2.exists());

    // Third-party concurrent write safety during rollback across Modify, Add, and Delete:
    // - `a.txt` (Modify): overwritten by a third party -> MUST be preserved!
    // - `c.txt` (Add): created by a third party with different contents -> MUST NOT be deleted!
    // - `b.txt` (Delete): deleted by delivery, then recreated by a third party -> MUST be preserved!
    // - `d.txt` (Modify): untouched since delivery wrote `after-d` -> cleanly rolled back to `before-d`.
    fs::write(source.join("a.txt"), "before-a").unwrap();
    fs::write(source.join("b.txt"), "before-b").unwrap();
    fs::write(source.join("d.txt"), "before-d").unwrap();
    let _ = fs::remove_file(source.join("c.txt"));
    fs::write(export.join("d.txt"), "after-d").unwrap();
    let backup3 = dir.0.join("backup3");
    let ops3 = vec![
        PlannedOp::Write {
            rel_path: "a.txt".into(),
            change: "modified".into(),
            exported_path: export.join("a.txt"),
            expected_source: inspect_manifest_entry(&source.join("a.txt")).unwrap(),
            workspace_entry: inspect_manifest_entry(&export.join("a.txt"))
                .unwrap()
                .unwrap(),
        },
        PlannedOp::Write {
            rel_path: "c.txt".into(),
            change: "added".into(),
            exported_path: export.join("c.txt"),
            expected_source: None,
            workspace_entry: inspect_manifest_entry(&export.join("c.txt"))
                .unwrap()
                .unwrap(),
        },
        PlannedOp::Delete {
            rel_path: "b.txt".into(),
            expected_source: inspect_manifest_entry(&source.join("b.txt")).unwrap(),
        },
        PlannedOp::Write {
            rel_path: "d.txt".into(),
            change: "modified".into(),
            exported_path: export.join("d.txt"),
            expected_source: inspect_manifest_entry(&source.join("d.txt")).unwrap(),
            workspace_entry: inspect_manifest_entry(&export.join("d.txt"))
                .unwrap()
                .unwrap(),
        },
    ];
    let pending3 =
        create_delivery_backup("tx-3", "ws-1", &source, "commit-3", &backup3, &ops3).unwrap();

    // Simulate delivery completing writes, then third party modifying a/c/b before rollback runs.
    fs::write(source.join("a.txt"), "third-party-edit-a").unwrap();
    fs::write(source.join("c.txt"), "third-party-created-c").unwrap();
    fs::write(source.join("b.txt"), "third-party-recreated-b").unwrap();
    fs::write(source.join("d.txt"), "after-d").unwrap();

    let report3 = rollback_pending_delivery(&pending3).unwrap();
    assert_eq!(report3.restored, vec!["d.txt".to_owned()]);
    assert_eq!(report3.preserved_third_party.len(), 3);
    assert!(report3.preserved_third_party.contains(&"a.txt".to_owned()));
    assert!(report3.preserved_third_party.contains(&"b.txt".to_owned()));
    assert!(report3.preserved_third_party.contains(&"c.txt".to_owned()));
    assert_eq!(
        fs::read_to_string(source.join("a.txt")).unwrap(),
        "third-party-edit-a"
    );
    assert_eq!(
        fs::read_to_string(source.join("c.txt")).unwrap(),
        "third-party-created-c"
    );
    assert_eq!(
        fs::read_to_string(source.join("b.txt")).unwrap(),
        "third-party-recreated-b"
    );
    assert_eq!(
        fs::read_to_string(source.join("d.txt")).unwrap(),
        "before-d"
    );
    // Backup directory stays on disk whenever third-party files were preserved.
    assert!(backup3.exists());
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = StdCommand::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Tester")
        .env("GIT_AUTHOR_EMAIL", "tester@example.com")
        .env("GIT_COMMITTER_NAME", "Tester")
        .env("GIT_COMMITTER_EMAIL", "tester@example.com")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn tree_contains_bytes(root: &Path, needle: &[u8]) -> bool {
    let Ok(entries) = fs::read_dir(root) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_dir() {
            if tree_contains_bytes(&path, needle) {
                return true;
            }
        } else if meta.file_type().is_file()
            && let Ok(bytes) = fs::read(&path)
            && bytes.windows(needle.len()).any(|w| w == needle)
        {
            return true;
        }
    }
    false
}

#[test]
fn git_staging_excludes_source_objects_history_logs_fetch_head_and_supports_offline_git() {
    let dir = Temp::new();
    let repo = dir.0.join("git-repo");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::write(repo.join(".gitignore"), "build/\n").unwrap();
    fs::write(repo.join("src/main.rs"), "fn main() {}\n").unwrap();
    // Commit 1 includes a leaked secret file, Commit 2 deletes it -> secret remains in `.git/objects` & `.git/logs`!
    fs::write(
        repo.join("leaked_history.txt"),
        "SECRET_TOKEN=git-history-leak-9999\n",
    )
    .unwrap();
    run_git(&repo, &["init", "-q", "-b", "main"]);
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-q", "-m", "initial with secret"]);
    run_git(&repo, &["rm", "-q", "leaked_history.txt"]);
    run_git(&repo, &["commit", "-q", "-m", "remove secret"]);

    // Add remote token in `.git/config`, `FETCH_HEAD`, remote ref, hook, working-tree `.env`, ignored dir, nested `.git`.
    run_git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://ghp_secret_token_42@github.com/org/private.git",
        ],
    );
    fs::write(
        repo.join(".git/FETCH_HEAD"),
        "deadbeef\tbranch 'main' of https://fetch-head-leak-8888@example.com/repo.git\n",
    )
    .unwrap();
    fs::create_dir_all(repo.join(".git/refs/remotes/origin")).unwrap();
    fs::write(repo.join(".git/refs/remotes/origin/main"), "deadbeef\n").unwrap();
    fs::create_dir_all(repo.join(".git/hooks")).unwrap();
    fs::write(
        repo.join(".git/hooks/post-checkout"),
        "#!/bin/sh\necho pwn\n",
    )
    .unwrap();
    fs::create_dir_all(repo.join("sub/.git/objects")).unwrap();
    fs::write(repo.join("sub/.git/config"), "nested-secret-token\n").unwrap();
    fs::write(repo.join("sub/mod.rs"), "pub fn sub() {}\n").unwrap();
    fs::write(repo.join(".env"), "API_KEY=env-leak-7777\n").unwrap();
    fs::create_dir_all(repo.join("build")).unwrap();
    fs::write(repo.join("build/out.o"), "ignored").unwrap();

    let staging = dir.0.join("staging");
    let paths = local_policy(&dir.0).paths;
    let staged = stage_source(&repo, &staging, &paths, &[], false).unwrap();

    assert!(staged.manifest.contains_key("src/main.rs"));
    assert!(staged.manifest.contains_key("sub/mod.rs"));
    assert!(!staged.manifest.contains_key(".env"));
    assert!(!staged.manifest.contains_key("build/out.o"));

    // Verify ZERO source `.git` history, objects, FETCH_HEAD, logs, hooks, remotes, or nested `.git` leaked!
    assert!(!staging.join(".git/FETCH_HEAD").exists());
    assert!(!staging.join(".git/logs").exists());
    assert!(!staging.join(".git/hooks").exists());
    assert!(!staging.join(".git/refs/remotes").exists());
    assert!(!staging.join("sub/.git").exists());
    assert!(!staging.join(".env").exists());
    assert!(!staging.join("build").exists());

    // Check every git object in the staged repo (including uncompressed object payloads!) for leaks.
    let all_objects = run_git(&staging, &["cat-file", "--batch-all-objects", "--batch"]);
    for forbidden in [
        "git-history-leak-9999",
        "fetch-head-leak-8888",
        "ghp_secret_token_42",
        "env-leak-7777",
        "nested-secret-token",
        "initial with secret",
    ] {
        assert!(
            !all_objects.contains(forbidden),
            "staged git objects leaked `{forbidden}`"
        );
        assert!(
            !tree_contains_bytes(&staging, forbidden.as_bytes()),
            "staging tree leaked `{forbidden}`"
        );
    }

    // Verify clean single-commit offline git workflow works inside the staged workspace!
    assert_eq!(
        run_git(&staging, &["rev-list", "--count", "HEAD"]).trim(),
        "1"
    );
    assert!(
        run_git(&staging, &["status", "--porcelain"])
            .trim()
            .is_empty()
    );
    fs::write(
        staging.join("src/main.rs"),
        "fn main() { println!(\"ok\"); }\n",
    )
    .unwrap();
    let diff = run_git(&staging, &["diff"]);
    assert!(diff.contains("println!"));
    run_git(&staging, &["add", "src/main.rs"]);
    run_git(
        &staging,
        &["commit", "-q", "-m", "offline workspace commit"],
    );
    assert_eq!(
        run_git(&staging, &["rev-list", "--count", "HEAD"]).trim(),
        "2"
    );
}

#[cfg(unix)]
fn make_stub_layerfs(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let stub = dir.join("fake-layerfs-stateful.sh");
    let state_dir = dir.join("stub-layerfs-state");
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(
        &stub,
        format!(
            r#"#!/bin/sh
set -eu
STATE="{state}"
mkdir -p "$STATE"
for arg in "$@"; do
  case "$arg" in
    --version) echo "layerfs 2.0.1"; exit 0 ;;
  esac
done
sub1="${{1:-}}"; sub2="${{2:-}}"
case "$sub1:$sub2" in
  home:init) echo '{{"home":"/tmp/stub"}}' ;;
  store:create) echo '{{"ok":true}}' ;;
  project:init)
    proj="${{3:-}}"
    from="${{4:-}}"
    safe_proj=$(printf '%s' "$proj" | tr '/' '_')
    rm -rf "$STATE/proj-$safe_proj"
    if [ -n "$from" ] && [ -d "$from" ]; then
      cp -R "$from" "$STATE/proj-$safe_proj"
    fi
    echo '{{"commit":"c-init"}}'
    ;;
  branch:fork) echo '{{"commit":"c-fork"}}' ;;
  branch:get) echo '{{"commit":"c-head"}}' ;;
  workspace:mount)
    proj="${{3:-}}"
    mount_path=""
    ws_name="ws"
    prev=""
    for a in "$@"; do
      if [ "$prev" = "--path" ]; then mount_path="$a"; fi
      if [ "$prev" = "--name" ]; then ws_name="$a"; fi
      prev="$a"
    done
    safe_proj=$(printf '%s' "$proj" | tr '/' '_')
    mkdir -p "$mount_path"
    if [ -d "$STATE/proj-$safe_proj" ]; then
      cp -R "$STATE/proj-$safe_proj/." "$mount_path/"
    fi
    printf 'dirty\n' > "$STATE/dirty-$ws_name"
    printf '{{"workspace":"host:%s","path":"%s","branch":"b","commit":"c-init"}}\n' "$ws_name" "$mount_path"
    ;;
  workspace:doctor) echo '{{"workspace":"host:ws","status":"ok"}}' ;;
  workspace:status)
    ws="${{3:-host:ws}}"
    ws_name="${{ws#host:}}"
    if [ -f "$STATE/dirty-$ws_name" ]; then
      echo '{{"changes":[{{"path":"/a.txt","change":"modified","type":"file"}}],"changes_count":null,"state":"ready","branch_moved":false,"commit":"c-init","branch_head":"c-init"}}'
    else
      echo '{{"changes":[],"changes_count":null,"state":"ready","branch_moved":false,"commit":"c-auto-1","branch_head":"c-auto-1"}}'
    fi
    ;;
  workspace:commit)
    ws="${{3:-host:ws}}"
    ws_name="${{ws#host:}}"
    rm -f "$STATE/dirty-$ws_name"
    echo '{{"commit":"c-auto-1","unchanged":false}}'
    ;;
  commit:diff)
    echo '{{"changes":[{{"path":"/a.txt","change":"modified","type":"file"}}]}}'
    ;;
  workspace:unmount|branch:remove|project:delete) echo '{{"ok":true}}' ;;
  *) echo '{{"ok":true}}' ;;
esac
"#,
            state = state_dir.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    stub
}

fn write_test_session_file(path: &Path, entries: &[(&str, &str, &Path, u64)]) {
    let list: Vec<Value> = entries
        .iter()
        .map(|(id, title, cwd, ts)| {
            json!({
                "id": id,
                "title": title,
                "cwd": cwd,
                "created": ts,
                "last_used": ts,
                "turns": 1,
                "context_tokens": 0,
                "last_prompt": "work",
                "last_result": "done",
                "history": []
            })
        })
        .collect();
    fs::write(path, serde_json::to_vec(&list).unwrap()).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn broad_source_directories_are_rejected_for_auto_import() {
    let dir = Temp::new();
    let home = dir.0.join("fake-home");
    let data_dir = home.join(".cortana");
    let mount_root = dir.0.join("mounts");
    fs::create_dir_all(home.join("Desktop")).unwrap();
    fs::create_dir_all(home.join("Documents/GitHub/my-repo")).unwrap();
    fs::create_dir_all(home.join("Downloads")).unwrap();
    fs::create_dir_all(home.join("Library/Application Support")).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&mount_root).unwrap();

    let paths = local_policy(&home).paths;
    let excluded = vec![data_dir.clone(), mount_root.clone()];

    for bad in [
        PathBuf::from("/"),
        PathBuf::from("/tmp"),
        home.clone(),
        home.join("Desktop"),
        home.join("Documents"),
        home.join("Downloads"),
        home.join("Library"),
        home.join("Library/Application Support"),
        dir.0.clone(), // ancestor of `mount_root`
        mount_root.clone(),
    ] {
        assert!(
            validate_import_source(&bad, &paths, &excluded).is_err(),
            "expected broad/internal dir to be rejected: {}",
            bad.display()
        );
    }

    // Specific repository nested under `$HOME/Documents/GitHub/my-repo` MUST remain allowed.
    assert!(
        validate_import_source(&home.join("Documents/GitHub/my-repo"), &paths, &excluded).is_ok()
    );

    // End-to-end check through `CodeAgentDispatcher`: calling `claude_code(cwd = $HOME)` with LayerFS ON is denied!
    let stub = make_stub_layerfs(&dir.0);
    let mut cfg = LayerfsConfig {
        enabled: true,
        command: stub,
        root: data_dir.join("layerfs/store"),
        mount_root: mount_root.clone(),
    };
    let mut policy = local_policy(&home);
    policy.bypass = true;
    policy.file_mode = ApprovalMode::Allow;
    let manager = LayerfsManager::new(
        cfg.clone(),
        &data_dir,
        policy,
        Arc::new(Owners::default().with_bypass(true)),
    );
    let settings = make_app_settings(&dir.0, Some(manager));
    let store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let dispatcher = CodeAgentDispatcher::new(&settings, store.clone(), settings.layerfs.clone());
    let run = task_run_context(store);
    let mut call = ToolCall {
        id: "broad-home".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "inspect", "cwd": home, "title": "home"}),
    };
    match dispatcher.before_tool_call(&run, &mut call).await.unwrap() {
        ToolDecision::Deny(msg) => assert!(msg.contains("拒绝"), "{msg}"),
        other => panic!("expected Deny for $HOME auto-import, got {other:?}"),
    }
    cfg.enabled = false;
}

#[cfg(unix)]
#[tokio::test]
async fn sessions_tools_discover_layerfs_mounts_by_source_cwd_and_disabled_mode_blocks_old_mounts()
{
    let dir = Temp::new();
    let repo = dir.0.join("repo");
    let other_repo = dir.0.join("other-repo");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&other_repo).unwrap();
    fs::write(repo.join("main.rs"), "fn main() {}\n").unwrap();
    fs::write(other_repo.join("lib.rs"), "pub fn x() {}\n").unwrap();

    let stub = make_stub_layerfs(&dir.0);
    let manager_on = make_bypass_manager(&dir.0, stub.clone(), true);
    let settings_on = make_app_settings(&dir.0, Some(manager_on.clone()));
    let store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let dispatcher_on =
        CodeAgentDispatcher::new(&settings_on, store.clone(), settings_on.layerfs.clone());
    let run = task_run_context(store.clone());

    // 1. Start both a Claude Code session and a Codex session from `repo` (LayerFS ON).
    let mut cc_call = ToolCall {
        id: "s-cc-1".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "work", "cwd": repo, "title": "cc feature"}),
    };
    assert_eq!(
        dispatcher_on
            .before_tool_call(&run, &mut cc_call)
            .await
            .unwrap(),
        ToolDecision::Proceed
    );
    let cc_mount = PathBuf::from(cc_call.arguments["cwd"].as_str().unwrap());
    dispatcher_on
        .after_tool_call(
            &run,
            &cc_call,
            &ToolResult {
                call_id: cc_call.id.clone(),
                name: "claude_code".into(),
                content: json!({"session": "cc-mounted-1"}).to_string(),
                is_error: false,
                images: Vec::new(),
            },
        )
        .await
        .unwrap();

    let codex_store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let codex_run = task_run_context(codex_store);
    codex_run
        .tape
        .append(
            cortana_core::EntryKind::Message(cortana_core::Message::User("请用 Codex 处理".into())),
            Value::Null,
        )
        .await
        .unwrap();
    let mut cx_call = ToolCall {
        id: "s-cx-1".into(),
        name: "codex".into(),
        arguments: json!({"prompt": "work", "cwd": repo, "title": "cx feature"}),
    };
    assert_eq!(
        dispatcher_on
            .before_tool_call(&codex_run, &mut cx_call)
            .await
            .unwrap(),
        ToolDecision::Proceed
    );
    let cx_mount = PathBuf::from(cx_call.arguments["cwd"].as_str().unwrap());
    dispatcher_on
        .after_tool_call(
            &codex_run,
            &cx_call,
            &ToolResult {
                call_id: cx_call.id.clone(),
                name: "codex".into(),
                content: json!({"session": "cx-mounted-1"}).to_string(),
                is_error: false,
                images: Vec::new(),
            },
        )
        .await
        .unwrap();

    // Persist session ledgers exactly as ClaudeCode / Codex registries do (mounted cwd + unrelated direct session).
    write_test_session_file(
        &dir.0.join("data/claude-code-sessions.json"),
        &[
            ("cc-mounted-1", "cc feature", &cc_mount, 2000),
            ("cc-other-direct", "other", &other_repo, 1500),
        ],
    );
    write_test_session_file(
        &dir.0.join("data/codex-sessions.json"),
        &[("cx-mounted-1", "cx feature", &cx_mount, 2100)],
    );

    // 2. Simulate full backend restart: construct fresh LayerfsManager + CodeAgentDispatcher!
    let restarted_manager = make_bypass_manager(&dir.0, stub.clone(), true);
    let restarted_settings = make_app_settings(&dir.0, Some(restarted_manager));
    let restarted_dispatcher = CodeAgentDispatcher::new(
        &restarted_settings,
        store.clone(),
        restarted_settings.layerfs.clone(),
    );
    let tools = restarted_dispatcher.tools();
    let cc_sessions_tool = tools
        .iter()
        .find(|t| t.spec().name == "claude_code_sessions")
        .unwrap();
    let cx_sessions_tool = tools
        .iter()
        .find(|t| t.spec().name == "codex_sessions")
        .unwrap();
    let tool_ctx = ToolContext {
        run: run.clone(),
        call: ToolCall {
            id: "list-1".into(),
            name: "claude_code_sessions".into(),
            arguments: json!({"cwd": repo}),
        },
    };

    // Querying by original `repo` cwd MUST discover both mounted sessions with source metadata!
    let cc_list: Vec<Value> = serde_json::from_str(
        &cc_sessions_tool
            .call(&tool_ctx, json!({"cwd": repo}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cc_list.len(), 1, "cc_list={cc_list:?}");
    assert_eq!(cc_list[0]["id"], json!("cc-mounted-1"));
    assert_eq!(cc_list[0]["layerfs_managed"], json!(true));
    assert_eq!(
        PathBuf::from(cc_list[0]["source_root"].as_str().unwrap()),
        fs::canonicalize(&repo).unwrap()
    );

    let cx_list: Vec<Value> = serde_json::from_str(
        &cx_sessions_tool
            .call(&tool_ctx, json!({"cwd": repo}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cx_list.len(), 1, "cx_list={cx_list:?}");
    assert_eq!(cx_list[0]["id"], json!("cx-mounted-1"));
    assert_eq!(cx_list[0]["layerfs_managed"], json!(true));
    assert_eq!(
        PathBuf::from(cx_list[0]["source_root"].as_str().unwrap()),
        fs::canonicalize(&repo).unwrap()
    );

    // Single-session detail view must also carry LayerFS metadata.
    let cc_detail: Value = serde_json::from_str(
        &cc_sessions_tool
            .call(&tool_ctx, json!({"session": "cc-mounted-1"}))
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(cc_detail["layerfs_managed"], json!(true));
    assert!(cc_detail["layerfs_workspace"].as_str().is_some());

    // Resume after simulated restart with LayerFS ON must succeed.
    let mut resume_on = ToolCall {
        id: "resume-on".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "continue", "session": "cc-mounted-1"}),
    };
    assert_eq!(
        restarted_dispatcher
            .before_tool_call(&run, &mut resume_on)
            .await
            .unwrap(),
        ToolDecision::Proceed
    );
    restarted_dispatcher
        .after_tool_call(
            &run,
            &resume_on,
            &ToolResult {
                call_id: resume_on.id.clone(),
                name: "claude_code".into(),
                content: json!({"session": "cc-mounted-1"}).to_string(),
                is_error: false,
                images: Vec::new(),
            },
        )
        .await
        .unwrap();

    // 3. Turn LayerFS OFF and construct a fresh dispatcher (simulating toggle OFF + restart).
    let manager_off = make_bypass_manager(&dir.0, stub, false);
    let settings_off = make_app_settings(&dir.0, Some(manager_off));
    let dispatcher_off =
        CodeAgentDispatcher::new(&settings_off, store.clone(), settings_off.layerfs.clone());

    // Resuming old LayerFS-managed Claude Code & Codex sessions MUST BE DENIED (no empty-mount write).
    let mut cc_off_resume = ToolCall {
        id: "cc-off-resume".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "continue", "session": "cc-mounted-1"}),
    };
    match dispatcher_off
        .before_tool_call(&run, &mut cc_off_resume)
        .await
        .unwrap()
    {
        ToolDecision::Deny(msg) => assert!(msg.contains("LayerFS 已关闭"), "{msg}"),
        other => {
            panic!("expected Deny resuming old LayerFS Claude session when OFF, got {other:?}")
        }
    }

    let mut cx_off_resume = ToolCall {
        id: "cx-off-resume".into(),
        name: "codex".into(),
        arguments: json!({"prompt": "continue", "session": "cx-mounted-1"}),
    };
    match dispatcher_off
        .before_tool_call(&codex_run, &mut cx_off_resume)
        .await
        .unwrap()
    {
        ToolDecision::Deny(msg) => assert!(msg.contains("LayerFS 已关闭"), "{msg}"),
        other => panic!("expected Deny resuming old LayerFS Codex session when OFF, got {other:?}"),
    }

    // Explicitly passing a LayerFS mount path while OFF MUST ALSO BE DENIED.
    let mut explicit_mount = ToolCall {
        id: "cc-off-mount".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "edit", "cwd": cc_mount, "title": "bad"}),
    };
    match dispatcher_off
        .before_tool_call(&run, &mut explicit_mount)
        .await
        .unwrap()
    {
        ToolDecision::Deny(msg) => assert!(msg.contains("LayerFS 已关闭"), "{msg}"),
        other => panic!("expected Deny launching inside mount path when OFF, got {other:?}"),
    }

    // Normal sessions on non-LayerFS directories continue working unchanged when LayerFS is OFF!
    let mut normal_call = ToolCall {
        id: "cc-off-normal".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "work", "cwd": repo, "title": "normal"}),
    };
    assert_eq!(
        dispatcher_off
            .before_tool_call(&run, &mut normal_call)
            .await
            .unwrap(),
        ToolDecision::Proceed
    );
    assert_eq!(normal_call.arguments["cwd"], json!(repo));

    let mut normal_resume = ToolCall {
        id: "cc-off-normal-resume".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "continue", "session": "cc-other-direct"}),
    };
    assert_eq!(
        dispatcher_off
            .before_tool_call(&run, &mut normal_resume)
            .await
            .unwrap(),
        ToolDecision::Proceed
    );
}

#[cfg(unix)]
#[tokio::test]
async fn stale_baseline_undelivered_cleanup_and_busy_workspace_guards() {
    let dir = Temp::new();
    let repo = dir.0.join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("a.txt"), "v1\n").unwrap();

    let stub = make_stub_layerfs(&dir.0);
    let manager = make_bypass_manager(&dir.0, stub, true);
    let store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let run = task_run_context(store);

    // 1. First import creates proj-1 + ws-1.
    let first = manager
        .create_workspace(&repo, Some("old"), true, false, false)
        .await
        .unwrap();
    let proj1 = first["project_id"].as_str().unwrap().to_owned();
    let ws1 = first["workspace_id"].as_str().unwrap().to_owned();
    let ws1_mount = PathBuf::from(first["mount_path"].as_str().unwrap());
    assert_eq!(first["reused_project"], json!(false));

    // Unchanged source reuses proj-1.
    let reused = manager
        .create_workspace(&repo, Some("same"), true, false, false)
        .await
        .unwrap();
    assert_eq!(reused["project_id"], json!(proj1));
    assert_eq!(reused["reused_project"], json!(true));
    assert_eq!(reused["reimported_due_to_source_change"], json!(false));

    // 2. Externally modify `repo` -> creating a new workspace MUST import a fresh project without
    //    damaging `ws1` on `proj1`!
    fs::write(ws1_mount.join("a.txt"), "ws1-in-progress\n").unwrap();
    fs::write(repo.join("a.txt"), "v2-external\n").unwrap();

    let fresh = manager
        .create_workspace(&repo, Some("new"), true, false, false)
        .await
        .unwrap();
    let proj2 = fresh["project_id"].as_str().unwrap().to_owned();
    assert_ne!(proj2, proj1);
    assert_eq!(fresh["reused_project"], json!(false));
    assert_eq!(fresh["reimported_due_to_source_change"], json!(true));
    assert_eq!(fresh["superseded_project_id"], json!(proj1));
    let ws2_mount = PathBuf::from(fresh["mount_path"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(ws2_mount.join("a.txt")).unwrap(),
        "v2-external\n"
    );
    // Old workspace `ws1` must still be mounted and untouched!
    assert_eq!(
        fs::read_to_string(ws1_mount.join("a.txt")).unwrap(),
        "ws1-in-progress\n"
    );

    // 3. Auto-checkpoint makes `dirty == 0`, yet `cleanup(discard = false)` MUST NOT destroy `ws1`!
    manager
        .finish_code_agent_turn(&ws1, CodeAgentId::ClaudeCode, Some("sess-1"))
        .await;
    let refuse_cleanup = manager
        .cleanup(Some(&ws1), None, None, false, false)
        .await
        .unwrap();
    assert!(refuse_cleanup["unmounted"].as_array().unwrap().is_empty());
    let skipped_reason = refuse_cleanup["skipped"][0]["reason"].as_str().unwrap();
    assert!(skipped_reason.contains("未交付"), "{refuse_cleanup}");
    assert!(ws1_mount.is_dir());

    // 4. Busy workspace protection: while busy lease is held, cleanup/restore/deliver refuse and recover skips!
    let busy_guard = manager.acquire_busy(&ws1);
    assert!(manager.is_busy(&ws1));

    let cleanup_err = manager
        .cleanup(Some(&ws1), None, None, true, false)
        .await
        .unwrap_err();
    assert!(
        cleanup_err.to_string().contains("正在运行 Code Agent"),
        "{cleanup_err}"
    );

    let batch_cleanup = manager
        .cleanup(None, Some(&proj1), None, true, true)
        .await
        .unwrap();
    assert!(
        batch_cleanup["deleted_projects"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        batch_cleanup["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["workspace_id"] == json!(ws1))
    );

    let restore_err = manager.restore_workspace(&ws1, None).await.unwrap_err();
    assert!(
        restore_err.to_string().contains("正在运行 Code Agent"),
        "{restore_err}"
    );

    let deliver_err = manager
        .deliver_workspace(&run, &ws1, false, None, false, None)
        .await
        .unwrap_err();
    assert!(
        deliver_err.to_string().contains("正在运行 Code Agent"),
        "{deliver_err}"
    );

    let recover_busy = manager.recover(None).await.unwrap();
    assert!(
        recover_busy["skipped_busy"]
            .as_array()
            .unwrap()
            .contains(&json!(ws1)),
        "{recover_busy}"
    );

    // Dropping the RAII guard releases busy state immediately (simulating turn end or cancellation).
    drop(busy_guard);
    assert!(!manager.is_busy(&ws1));
    let force_cleanup = manager
        .cleanup(Some(&ws1), None, None, true, false)
        .await
        .unwrap();
    assert_eq!(force_cleanup["unmounted"], json!([ws1]));
}

/// Real LayerFS v2.0.1 end-to-end verification against a synthetic project.
///
/// Runs when `CORTANA_REAL_LAYERFS_BIN` points to an official `layerfs` binary.
/// Covers: filtered import, prepared baseline CoW reuse, parallel isolation,
/// stage snapshots & rollback (including untracked files), crash/unmount recovery,
/// both Claude Code & Codex routing/resume/unbound-denial, conflict detection,
/// safe delivery, and complete cleanup/reclamation.
#[tokio::test]
async fn real_layerfs_end_to_end_synthetic_project() {
    let Ok(bin) = std::env::var("CORTANA_REAL_LAYERFS_BIN") else {
        return;
    };
    let bin = PathBuf::from(bin);
    assert!(
        bin.is_file(),
        "CORTANA_REAL_LAYERFS_BIN not found: {}",
        bin.display()
    );

    let dir = Temp::new();
    // Ensure any layerfs-daemon spawned for this isolated temp root is terminated when the test exits.
    struct DaemonCleanup(PathBuf);
    impl Drop for DaemonCleanup {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                let pattern = self.0.join("data/layerfs/store");
                let _ = std::process::Command::new("pkill")
                    .args(["-f", &pattern.to_string_lossy()])
                    .status();
            }
        }
    }
    let _daemon_cleanup = DaemonCleanup(dir.0.clone());
    let source = dir.0.join("synth-repo");
    fs::create_dir_all(source.join("src")).unwrap();
    fs::create_dir_all(source.join("target")).unwrap();

    fs::write(source.join(".gitignore"), "target/\ndeps-cache/\n*.tmp\n").unwrap();
    fs::write(
        source.join("src/lib.rs"),
        "pub fn version() -> &'static str { \"v0\" }\n",
    )
    .unwrap();
    fs::write(source.join("src/shared.txt"), "base-shared\n").unwrap();
    fs::write(source.join(".env.example"), "API_SECRET=replace-me\n").unwrap();
    // Real synthetic Git history with a deleted secret in `.git/objects`, remote token in config,
    // `FETCH_HEAD`, reflogs, and hook script so we verify ZERO leakage inside real LayerFS NFS mount!
    fs::write(
        source.join("old_secret.txt"),
        "OLD_COMMIT_SECRET=real-layerfs-history-leak\n",
    )
    .unwrap();
    run_git(&source, &["init", "-q", "-b", "main"]);
    run_git(&source, &["add", "-A"]);
    run_git(
        &source,
        &["commit", "-q", "-m", "commit with leaked secret"],
    );
    run_git(&source, &["rm", "-q", "old_secret.txt"]);
    run_git(&source, &["commit", "-q", "-m", "delete leaked secret"]);
    run_git(
        &source,
        &[
            "remote",
            "add",
            "origin",
            "https://tok_real_secret@host/x.git",
        ],
    );
    fs::write(
        source.join(".git/FETCH_HEAD"),
        "abcd1234\tbranch 'main' of https://fetch-token-secret@host/x.git\n",
    )
    .unwrap();
    fs::create_dir_all(source.join(".git/hooks")).unwrap();
    fs::write(source.join(".git/hooks/pre-push"), "#!/bin/sh\nexit 1\n").unwrap();
    fs::write(source.join(".env"), "API_SECRET=must-not-be-imported\n").unwrap();
    fs::write(source.join("target/stale.bin"), "stale-host-build").unwrap();

    let manager = make_bypass_manager(&dir.0, bin.clone(), true);
    let store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let run = task_run_context(store.clone());

    // 1. Verify availability probe sees real LayerFS 2.0.1.
    let avail = manager.refresh_availability().await;
    assert!(
        avail.available,
        "real layerfs should be available: {avail:?}"
    );
    assert_eq!(avail.version.as_deref(), Some("2.0.1"));

    // 2. Filtered import & baseline workspace creation.
    let created = manager
        .create_workspace(&source, Some("baseline-prep"), true, false, false)
        .await
        .unwrap();
    let project_id = created["project_id"].as_str().unwrap().to_owned();
    let base_ws = created["workspace_id"].as_str().unwrap().to_owned();
    let base_mount = PathBuf::from(created["mount_path"].as_str().unwrap());

    assert!(base_mount.join("src/lib.rs").exists());
    assert!(base_mount.join(".env.example").exists());
    assert!(
        !base_mount.join(".env").exists(),
        ".env must NOT be imported"
    );
    assert!(
        !base_mount.join("target/stale.bin").exists(),
        ".gitignore target/ must NOT be imported"
    );
    assert!(
        !base_mount.join(".git/hooks/pre-push").exists(),
        ".git/hooks must NOT be imported"
    );
    assert!(!base_mount.join(".git/FETCH_HEAD").exists());
    assert!(!base_mount.join(".git/logs").exists());
    assert_eq!(
        run_git(&base_mount, &["rev-list", "--count", "HEAD"]).trim(),
        "1"
    );
    let mounted_objects = run_git(&base_mount, &["cat-file", "--batch-all-objects", "--batch"]);
    for leak in [
        "real-layerfs-history-leak",
        "tok_real_secret",
        "fetch-token-secret",
        "must-not-be-imported",
    ] {
        assert!(!mounted_objects.contains(leak), "NFS mount leaked {leak}");
        assert!(
            !tree_contains_bytes(&base_mount.join(".git"), leak.as_bytes()),
            "NFS .git leaked {leak}"
        );
    }
    // Offline git status works inside real NFS mount!
    assert!(
        run_git(&base_mount, &["status", "--porcelain"])
            .trim()
            .is_empty()
    );

    // 3. Prepare shared dependency/build cache inside baseline workspace & commit baseline.
    fs::create_dir_all(base_mount.join("deps-cache")).unwrap();
    fs::write(
        base_mount.join("deps-cache/prebuilt.rlib"),
        "warm-build-cache-46gb-saved",
    )
    .unwrap();
    let baseline = manager
        .commit_baseline(&base_ws, Some("warm deps and rust build cache"))
        .await
        .unwrap();
    assert!(baseline["baseline_commit"].as_str().is_some());

    // 4. Fork two parallel workspaces from prepared baseline (approach-a & approach-b).
    let ws_a = manager
        .fork_workspace(Some(&project_id), None, Some("approach-a"), None)
        .await
        .unwrap();
    let ws_b = manager
        .fork_workspace(Some(&project_id), None, Some("approach-b"), None)
        .await
        .unwrap();
    let ws_a_id = ws_a["workspace_id"].as_str().unwrap().to_owned();
    let mount_a = PathBuf::from(ws_a["mount_path"].as_str().unwrap());
    let mount_b = PathBuf::from(ws_b["mount_path"].as_str().unwrap());

    // Both parallel workspaces inherit the prepared build cache immediately via CoW.
    assert_eq!(
        fs::read_to_string(mount_a.join("deps-cache/prebuilt.rlib")).unwrap(),
        "warm-build-cache-46gb-saved"
    );
    assert_eq!(
        fs::read_to_string(mount_b.join("deps-cache/prebuilt.rlib")).unwrap(),
        "warm-build-cache-46gb-saved"
    );

    // Parallel isolated writes do not cross-contaminate each other or source_root.
    fs::write(
        mount_a.join("src/lib.rs"),
        "pub fn version() -> &'static str { \"v1-approach-a\" }\n",
    )
    .unwrap();
    fs::write(mount_a.join("src/feature_a.rs"), "pub const A: u32 = 1;\n").unwrap();
    fs::write(
        mount_b.join("src/lib.rs"),
        "pub fn version() -> &'static str { \"v1-approach-b\" }\n",
    )
    .unwrap();
    fs::write(mount_b.join("src/feature_b.rs"), "pub const B: u32 = 2;\n").unwrap();
    assert!(!mount_a.join("src/feature_b.rs").exists());
    assert!(!mount_b.join("src/feature_a.rs").exists());
    assert_eq!(
        fs::read_to_string(source.join("src/lib.rs")).unwrap(),
        "pub fn version() -> &'static str { \"v0\" }\n"
    );

    // 5. Stage snapshot & rollback including untracked files in approach-a.
    let snap1 = manager
        .snapshot_workspace(&ws_a_id, Some("stage 1 clean feature a"), false)
        .await
        .unwrap();
    let snap1_id = snap1["snapshot_id"].as_str().unwrap().to_owned();

    fs::write(
        mount_a.join("src/lib.rs"),
        "pub fn version() -> &'static str { \"v2-broken\" }\n",
    )
    .unwrap();
    fs::write(mount_a.join("untracked_experiment.txt"), "wrong-turn").unwrap();
    let _snap2 = manager
        .snapshot_workspace(&ws_a_id, Some("stage 2 broken experiment"), false)
        .await
        .unwrap();
    fs::write(mount_a.join("dirty_uncommitted.txt"), "dirty-untracked").unwrap();

    // Restore back to snap1: both committed stage-2 untracked file AND dirty untracked file vanish!
    let restored = manager
        .restore_workspace(&ws_a_id, Some(&snap1_id))
        .await
        .unwrap();
    assert_eq!(
        PathBuf::from(restored["mount_path"].as_str().unwrap()),
        mount_a
    );
    assert_eq!(
        fs::read_to_string(mount_a.join("src/lib.rs")).unwrap(),
        "pub fn version() -> &'static str { \"v1-approach-a\" }\n"
    );
    assert!(mount_a.join("src/feature_a.rs").exists());
    assert!(!mount_a.join("untracked_experiment.txt").exists());
    assert!(!mount_a.join("dirty_uncommitted.txt").exists());

    // 6. Both Code Agents routing, auto-provision, session binding & resume, and crash recovery.
    let settings = make_app_settings(&dir.0, Some(manager.clone()));
    let dispatcher = CodeAgentDispatcher::new(&settings, store.clone(), Some(manager.clone()));

    let mut cc_call = ToolCall {
        id: "cc-1".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "work in a", "cwd": mount_a, "title": "approach-a"}),
    };
    assert_eq!(
        dispatcher
            .before_tool_call(&run, &mut cc_call)
            .await
            .unwrap(),
        ToolDecision::Proceed
    );
    dispatcher
        .after_tool_call(
            &run,
            &cc_call,
            &ToolResult {
                call_id: "cc-1".into(),
                name: "claude_code".into(),
                content: json!({"session": "cc-sess-1", "cwd": mount_a}).to_string(),
                is_error: false,
                images: Vec::new(),
            },
        )
        .await
        .unwrap();

    let codex_store: Arc<dyn TapeStore> = Arc::new(InMemoryTapeStore::default());
    let codex_run = task_run_context(codex_store);
    codex_run
        .tape
        .append(
            cortana_core::EntryKind::Message(cortana_core::Message::User("请用 Codex 处理".into())),
            Value::Null,
        )
        .await
        .unwrap();
    let mut cx_call = ToolCall {
        id: "cx-1".into(),
        name: "codex".into(),
        arguments: json!({"prompt": "work in source", "cwd": source, "title": "codex-auto"}),
    };
    assert_eq!(
        dispatcher
            .before_tool_call(&codex_run, &mut cx_call)
            .await
            .unwrap(),
        ToolDecision::Proceed
    );
    let rewritten_cwd = PathBuf::from(cx_call.arguments["cwd"].as_str().unwrap());
    assert_ne!(
        rewritten_cwd, source,
        "Codex must NOT run directly in source_root"
    );
    assert_eq!(
        fs::read_to_string(rewritten_cwd.join("deps-cache/prebuilt.rlib")).unwrap(),
        "warm-build-cache-46gb-saved"
    );
    dispatcher
        .after_tool_call(
            &codex_run,
            &cx_call,
            &ToolResult {
                call_id: "cx-1".into(),
                name: "codex".into(),
                content: json!({"session": "cx-sess-1", "cwd": rewritten_cwd}).to_string(),
                is_error: false,
                images: Vec::new(),
            },
        )
        .await
        .unwrap();

    // Simulate abnormal unmount/crash of ws_a, then resume `cc-sess-1` -> auto-recovers mount at exact same mount_a!
    let ws_a_handle = {
        let ledger = Ledger::load(&dir.0.join("data/layerfs-workspaces.json")).unwrap();
        ledger
            .find_workspace(&ws_a_id)
            .unwrap()
            .layerfs_workspace
            .clone()
    };
    let cli = super::cli::LayerfsCli::new(&LayerfsConfig {
        enabled: true,
        command: bin.clone(),
        root: dir.0.join("data/layerfs/store"),
        mount_root: dir.0.join("mounts"),
    });
    cli.workspace_unmount(&ws_a_handle, true, true)
        .await
        .unwrap();

    let mut cc_resume = ToolCall {
        id: "cc-2".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "continue", "session": "cc-sess-1"}),
    };
    assert_eq!(
        dispatcher
            .before_tool_call(&run, &mut cc_resume)
            .await
            .unwrap(),
        ToolDecision::Proceed
    );
    assert_eq!(
        fs::read_to_string(mount_a.join("src/lib.rs")).unwrap(),
        "pub fn version() -> &'static str { \"v1-approach-a\" }\n"
    );

    // Busy workspace safety while `cc_resume` is actively running inside `ws_a`:
    // cleanup/restore/deliver refuse and recover skips `ws_a` without unmounting it!
    assert!(manager.is_busy(&ws_a_id));
    assert!(
        manager
            .cleanup(Some(&ws_a_id), None, None, true, false)
            .await
            .is_err()
    );
    assert!(manager.restore_workspace(&ws_a_id, None).await.is_err());
    let rec_busy = manager.recover(None).await.unwrap();
    assert!(
        rec_busy["skipped_busy"]
            .as_array()
            .unwrap()
            .contains(&json!(ws_a_id)),
        "{rec_busy}"
    );
    // Complete `cc_resume` turn (auto-checkpoint runs while busy lease is held, then releases).
    dispatcher
        .after_tool_call(
            &run,
            &cc_resume,
            &ToolResult {
                call_id: cc_resume.id.clone(),
                name: "claude_code".into(),
                content: json!({"session": "cc-sess-1"}).to_string(),
                is_error: false,
                images: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert!(!manager.is_busy(&ws_a_id));

    // Auto-checkpointed undelivered changes (`dirty == 0`) MUST NOT be destroyed by `cleanup(discard=false)`!
    let protected_cleanup = manager
        .cleanup(Some(&ws_a_id), None, None, false, false)
        .await
        .unwrap();
    assert!(
        protected_cleanup["unmounted"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        protected_cleanup["skipped"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("未交付"),
        "{protected_cleanup}"
    );

    // Verify offline git commit inside the real NFS mount works without touching source_root!
    run_git(&mount_a, &["add", "src/lib.rs"]);
    run_git(&mount_a, &["commit", "-q", "-m", "offline nfs commit"]);
    assert_eq!(
        run_git(&mount_a, &["rev-list", "--count", "HEAD"]).trim(),
        "2"
    );

    // Pre-LayerFS unbound session must be denied (zero silent fallback).
    let mut unbound = ToolCall {
        id: "cc-old".into(),
        name: "claude_code".into(),
        arguments: json!({"prompt": "continue old", "session": "legacy-pre-layerfs"}),
    };
    match dispatcher
        .before_tool_call(&run, &mut unbound)
        .await
        .unwrap()
    {
        ToolDecision::Deny(msg) => assert!(msg.contains("未绑定任何受管 LayerFS 工作区"), "{msg}"),
        other => panic!("expected Deny for unbound session, got {other:?}"),
    }

    // 7. Conflict detection: edit `src/shared.txt` in BOTH source_root and ws_a -> deliver must abort cleanly!
    fs::write(mount_a.join("src/shared.txt"), "workspace-a-edit\n").unwrap();
    fs::write(source.join("src/shared.txt"), "someone-elses-edit\n").unwrap();
    let conflict_res = manager
        .deliver_workspace(&run, &ws_a_id, false, None, false, Some("attempt deliver"))
        .await
        .unwrap();
    assert_eq!(conflict_res["status"], json!("conflict"));
    assert_eq!(
        conflict_res["conflicts"][0]["kind"],
        json!(ConflictKind::SourceModified)
    );
    assert_eq!(
        fs::read_to_string(source.join("src/lib.rs")).unwrap(),
        "pub fn version() -> &'static str { \"v0\" }\n"
    );
    assert_eq!(
        fs::read_to_string(source.join("src/shared.txt")).unwrap(),
        "someone-elses-edit\n"
    );

    // 8. Selective safe delivery of non-conflicting files from ws_a + security exclusion of `.env`.
    fs::write(mount_a.join(".env"), "LEAK=should-never-overwrite-source\n").unwrap();
    let delivered = manager
        .deliver_workspace(
            &run,
            &ws_a_id,
            false,
            Some(&[
                "src/lib.rs".into(),
                "src/feature_a.rs".into(),
                ".env".into(),
            ]),
            false,
            Some("deliver winning approach-a"),
        )
        .await
        .unwrap();
    assert_eq!(delivered["status"], json!("delivered"), "{delivered}");
    assert_eq!(delivered["partial_delivery"], json!(true), "{delivered}");
    assert_eq!(
        fs::read_to_string(source.join("src/lib.rs")).unwrap(),
        "pub fn version() -> &'static str { \"v1-approach-a\" }\n"
    );
    assert_eq!(
        fs::read_to_string(source.join("src/feature_a.rs")).unwrap(),
        "pub const A: u32 = 1;\n"
    );
    assert_eq!(
        fs::read_to_string(source.join(".env")).unwrap(),
        "API_SECRET=must-not-be-imported\n"
    );
    assert_eq!(
        fs::read_to_string(source.join("src/shared.txt")).unwrap(),
        "someone-elses-edit\n"
    );
    assert!(!source.join("deps-cache").exists());

    // Partial delivery still left `src/shared.txt` undelivered in `ws_a`, so `cleanup(discard=false)`
    // must STILL protect `ws_a` until explicit `discard=true`!
    let still_protected = manager
        .cleanup(Some(&ws_a_id), None, None, false, false)
        .await
        .unwrap();
    assert!(still_protected["unmounted"].as_array().unwrap().is_empty());

    // 8b. Post-delivery stale-baseline check: opening a brand-new workspace from `source` MUST
    //     import a fresh project seeing `"v1-approach-a"` WITHOUT harming older `ws_b` on `proj-1`!
    let post_delivery = manager
        .create_workspace(&source, Some("post-delivery"), true, false, false)
        .await
        .unwrap();
    let project2_id = post_delivery["project_id"].as_str().unwrap().to_owned();
    let ws_post_id = post_delivery["workspace_id"].as_str().unwrap().to_owned();
    let ws_post_mount = PathBuf::from(post_delivery["mount_path"].as_str().unwrap());
    assert_ne!(project2_id, project_id);
    assert_eq!(post_delivery["reused_project"], json!(false));
    assert_eq!(
        fs::read_to_string(ws_post_mount.join("src/lib.rs")).unwrap(),
        "pub fn version() -> &'static str { \"v1-approach-a\" }\n"
    );
    // Older sibling `ws_b` on `proj-1` remains completely intact and readable!
    assert_eq!(
        fs::read_to_string(mount_b.join("src/lib.rs")).unwrap(),
        "pub fn version() -> &'static str { \"v1-approach-b\" }\n"
    );

    // 9. Reclaim non-selected sibling workspaces first, then clean up remaining workspaces + projects.
    let reclaim_others = manager
        .cleanup(None, Some(&project_id), Some(&ws_a_id), true, false)
        .await
        .unwrap();
    assert!(reclaim_others["unmounted"].as_array().unwrap().len() >= 2);

    let reclaim_post = manager
        .cleanup(Some(&ws_post_id), Some(&project2_id), None, false, true)
        .await
        .unwrap();
    assert_eq!(reclaim_post["deleted_projects"], json!([project2_id]));

    let reclaim_all = manager
        .cleanup(None, Some(&project_id), None, true, true)
        .await
        .unwrap();
    assert_eq!(
        reclaim_all["deleted_projects"],
        json!([project_id]),
        "{reclaim_all}"
    );
    let final_ledger = Ledger::load(&dir.0.join("data/layerfs-workspaces.json")).unwrap();
    assert!(final_ledger.projects.is_empty());
    assert!(
        final_ledger
            .workspaces
            .iter()
            .all(|w| w.state == WorkspaceState::Archived)
    );
}
